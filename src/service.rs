use crate::{
    audio::AudioRuntime,
    capture::{AudioSender, Capture, CaptureType, ICaptureEvent},
    client::ClientManager,
    clipboard::{ClipboardPayload, SharedClipboardReassembler},
    config::{Config, ConfigClient},
    connect::LanMouseConnection,
    crypto,
    dns::{DnsEvent, DnsResolver},
    emulation::{Emulation, EmulationEvent},
    file_transfer::FileTransferServer,
    hotkey::{HotkeyAction, HotkeyBinding, HotkeyManager},
    listen::{LanMouseListener, ListenerCreationError},
    monitor_grid::{
        GridSnapshotReassembler, GridSnapshotSender, GridSnapshotUpdate, MonitorCatalogReassembler,
        MonitorCatalogSender, MonitorCatalogUpdate, local_grid_entries,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures::StreamExt;
use input_capture::CapturePoint;
use input_event::{MonitorDescriptor, MonitorId};
use lan_mouse_ipc::{
    AsyncFrontendListener, AudioMode, AudioPeerStatus, ClientHandle, FrontendEvent,
    FrontendRequest, IpcError, IpcListenerCreationError, MonitorGrid, Position, RemoteFileOffer,
    Status,
};
use lan_mouse_proto::{
    AudioMessage, ClipboardReassembler, ClipboardUpdateId, FileOfferAnnouncement,
    MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_TEXT_BYTES,
};
use log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, RwLock},
};
use thiserror::Error;
use tokio::{process::Command, signal, sync::Notify};

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error(transparent)]
    IpcListen(#[from] IpcListenerCreationError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    ListenError(#[from] ListenerCreationError),
    #[error("failed to load certificate: `{0}`")]
    Certificate(#[from] crypto::Error),
}

pub struct Service {
    /// configuration
    config: Config,
    /// input capture
    capture: Capture,
    audio: AudioRuntime,
    audio_sender: AudioSender,
    /// input emulation
    emulation: Emulation,
    /// dns resolver
    resolver: DnsResolver,
    /// frontend listener
    frontend_listener: AsyncFrontendListener,
    /// authorized public key sha256 fingerprints
    authorized_keys: Arc<RwLock<HashMap<String, String>>>,
    /// (outgoing) client information
    client_manager: ClientManager,
    hotkeys: HotkeyManager,
    focused_client: Option<ClientHandle>,
    /// current port
    port: u16,
    /// the public key fingerprint for (D)TLS
    public_key_fingerprint: String,
    /// notify for pending frontend events
    frontend_event_pending: Notify,
    /// frontend events queued for sending
    pending_frontend_events: VecDeque<FrontendEvent>,
    /// status of input capture (enabled / disabled)
    capture_status: Status,
    /// status of input emulation (enabled / disabled)
    emulation_status: Status,
    /// whether clipboard text updates are shared/applied
    clipboard_sharing: bool,
    /// random per-process origin prefix for update ids
    clipboard_origin: [u8; 8],
    /// monotonic per-process clipboard update sequence
    clipboard_sequence: u64,
    /// serves files copied on this device to peers that paste them
    file_transfer: FileTransferServer,
    /// keep track of registered connections to avoid duplicate barriers
    incoming_conns: HashSet<SocketAddr>,
    /// map from capture handle to connection info
    incoming_conn_info: HashMap<ClientHandle, Incoming>,
    incoming_audio_peers: HashMap<SocketAddr, ClientHandle>,
    next_trigger_handle: u64,
    monitor_grid: Option<MonitorGrid>,
    monitor_grid_enabled: bool,
    local_monitor_catalog: Vec<MonitorDescriptor>,
    local_capture_grid_support: Option<bool>,
    local_emulation_grid_support: Option<bool>,
    local_catalog_revision: u64,
    remote_monitor_catalogs: HashMap<String, Vec<MonitorDescriptor>>,
    client_peer_fingerprints: HashMap<ClientHandle, String>,
    catalog_reassemblers: HashMap<String, MonitorCatalogReassembler>,
    catalog_senders: HashMap<ClientHandle, MonitorCatalogSender>,
    incoming_catalog_senders: HashMap<SocketAddr, MonitorCatalogSender>,
    grid_reassembler: GridSnapshotReassembler,
    grid_senders: HashMap<ClientHandle, GridSnapshotSender>,
    incoming_grid_senders: HashMap<SocketAddr, GridSnapshotSender>,
    incoming_fingerprints: HashMap<SocketAddr, String>,
    peer_capabilities: HashMap<String, u8>,
}

#[derive(Debug)]
struct Incoming {
    fingerprint: String,
    addr: SocketAddr,
    pos: Position,
    monitor_id: Option<MonitorId>,
}

impl Service {
    pub async fn new(config: Config) -> Result<Self, ServiceError> {
        let client_manager = ClientManager::default();
        for client in config.clients() {
            client_manager.add_with_config(client);
        }

        // load certificate
        let cert = crypto::load_or_generate_key_and_cert(config.cert_path())?;
        let public_key_fingerprint = crypto::certificate_fingerprint(&cert);
        let clipboard_sharing = config.clipboard_sharing();
        let monitor_grid = config.monitor_grid();
        let monitor_grid_enabled = config.monitor_grid_enabled();
        let mut grid_reassembler = GridSnapshotReassembler::default();
        if let Some(grid) = monitor_grid.as_ref() {
            grid_reassembler.observe_applied(grid);
        }
        let clipboard_origin: [u8; 8] = uuid::Uuid::new_v4().as_bytes()[..8]
            .try_into()
            .expect("UUID prefix length");

        // create frontend communication adapter, exit if already running
        let frontend_listener = AsyncFrontendListener::new().await?;

        let authorized_keys = Arc::new(RwLock::new(config.authorized_fingerprints()));
        let clipboard_reassembler: SharedClipboardReassembler =
            Arc::new(tokio::sync::Mutex::new(ClipboardReassembler::default()));
        // listener + connection
        let listener = LanMouseListener::new(
            config.port(),
            cert.clone(),
            authorized_keys.clone(),
            clipboard_reassembler.clone(),
        )
        .await?;
        let conn =
            LanMouseConnection::new(cert.clone(), client_manager.clone(), clipboard_reassembler);
        let file_transfer = FileTransferServer::new(&cert, config.port());

        // input capture + emulation
        let capture_backend = config.capture_backend().map(|b| b.into());
        let capture = Capture::new(capture_backend, conn, config.release_bind());
        capture.set_monitor_grid(
            monitor_grid_enabled.then(|| monitor_grid.clone()).flatten(),
            public_key_fingerprint.clone(),
        );
        let audio_sender = capture.audio_sender();
        let mut audio = AudioRuntime::new();
        for (handle, client, _) in client_manager.get_client_states() {
            audio.register_peer(handle, client.audio.clone());
            if client.audio.mode != AudioMode::Off {
                audio.announce_peer(handle, client.audio, &audio_sender);
            }
        }
        let emulation_backend = config.emulation_backend().map(|b| b.into());
        let emulation = Emulation::new(emulation_backend, config.emulation_options(), listener);

        // create dns resolver
        let resolver = DnsResolver::new()?;

        let port = config.port();
        let service = Self {
            config,
            capture,
            audio,
            audio_sender,
            emulation,
            frontend_listener,
            resolver,
            authorized_keys,
            public_key_fingerprint,
            client_manager,
            hotkeys: HotkeyManager::new(),
            focused_client: None,
            frontend_event_pending: Default::default(),
            port,
            pending_frontend_events: Default::default(),
            capture_status: Default::default(),
            emulation_status: Default::default(),
            incoming_conn_info: Default::default(),
            incoming_audio_peers: Default::default(),
            incoming_conns: Default::default(),
            next_trigger_handle: 0,
            clipboard_sharing,
            clipboard_origin,
            clipboard_sequence: 0,
            file_transfer,
            monitor_grid,
            monitor_grid_enabled,
            local_monitor_catalog: Vec::new(),
            local_capture_grid_support: None,
            local_emulation_grid_support: None,
            local_catalog_revision: 1,
            remote_monitor_catalogs: HashMap::new(),
            client_peer_fingerprints: HashMap::new(),
            catalog_reassemblers: HashMap::new(),
            catalog_senders: HashMap::new(),
            incoming_catalog_senders: HashMap::new(),
            grid_reassembler,
            grid_senders: HashMap::new(),
            incoming_grid_senders: HashMap::new(),
            incoming_fingerprints: HashMap::new(),
            peer_capabilities: HashMap::new(),
        };
        for (handle, client, _) in service.client_manager.get_client_states() {
            if client.audio.mode != AudioMode::Off {
                service.resolve(handle);
            }
        }
        service.refresh_hotkeys();
        Ok(service)
    }

    pub async fn run(&mut self) -> Result<(), ServiceError> {
        let mut grid_retry = tokio::time::interval(std::time::Duration::from_secs(2));
        let active = self.client_manager.active_clients();
        for handle in active.iter() {
            // small hack: `activate_client()` checks, if the client
            // is already active in client_manager and does not create a
            // capture barrier in that case so we have to deactivate it first
            self.client_manager.deactivate_client(*handle);
        }

        for handle in active {
            self.activate_client(handle);
        }

        loop {
            tokio::select! {
                request = self.frontend_listener.next() => self.handle_frontend_request(request),
                _ = self.frontend_event_pending.notified() => self.handle_frontend_pending().await,
                event = self.emulation.event() => self.handle_emulation_event(event),
                event = self.capture.event() => self.handle_capture_event(event),
                action = self.hotkeys.next_action() => {
                    if let Some(action) = action {
                        self.handle_hotkey(action);
                    }
                },
                event = self.resolver.event() => self.handle_resolver_event(event),
                _ = grid_retry.tick() => self.retry_grid_snapshots(),
                _ = self.config.changed() => self.handle_config_change(),
                r = signal::ctrl_c() => break r.expect("failed to wait for CTRL+C"),
            }
        }

        log::info!("terminating service ...");
        log::debug!("terminating capture ...");
        self.capture.terminate().await;
        log::debug!("terminating emulation ...");
        self.emulation.terminate().await;
        log::debug!("terminating dns resolver ...");
        self.resolver.terminate().await;
        self.file_transfer.terminate();

        Ok(())
    }

    fn handle_frontend_request(&mut self, request: Option<Result<FrontendRequest, IpcError>>) {
        let request = match request.expect("frontend listener closed") {
            Ok(r) => r,
            Err(e) => return log::error!("error receiving request: {e}"),
        };
        match request {
            FrontendRequest::Activate(handle, active) => {
                self.set_client_active(handle, active);
                self.save_config();
            }
            FrontendRequest::AuthorizeKey(desc, fp) => {
                self.add_authorized_key(desc, fp);
                self.save_config();
            }
            FrontendRequest::ChangePort(port) => self.change_port(port),
            FrontendRequest::Create => {
                self.add_client();
                self.save_config();
            }
            FrontendRequest::Delete(handle) => {
                self.remove_client(handle);
                self.save_config();
            }
            FrontendRequest::EnableCapture => self.capture.reenable(),
            FrontendRequest::EnableEmulation => self.emulation.reenable(),
            FrontendRequest::Enumerate() => self.enumerate(),
            FrontendRequest::UpdateFixIps(handle, fix_ips) => {
                self.update_fix_ips(handle, fix_ips);
                self.save_config();
            }
            FrontendRequest::UpdateHostname(handle, host) => {
                self.update_hostname(handle, host);
                self.save_config();
            }
            FrontendRequest::UpdatePort(handle, port) => {
                self.update_port(handle, port);
                self.save_config();
            }
            FrontendRequest::UpdatePosition(handle, pos) => {
                self.update_pos(handle, pos);
                self.save_config();
            }
            FrontendRequest::UpdateKeyboardLayout(handle, layout) => {
                if self.client_manager.set_keyboard_layout(handle, layout) {
                    self.broadcast_client(handle);
                    self.save_config();
                }
            }
            FrontendRequest::ResolveDns(handle) => self.resolve(handle),
            FrontendRequest::Sync => self.sync_frontend(),
            FrontendRequest::RemoveAuthorizedKey(key) => {
                self.remove_authorized_key(key);
                self.save_config();
            }
            FrontendRequest::UpdateEnterHook(handle, enter_hook) => {
                self.update_enter_hook(handle, enter_hook)
            }
            FrontendRequest::UpdateLeaveHook(handle, leave_hook) => {
                self.update_leave_hook(handle, leave_hook)
            }
            FrontendRequest::UpdateAudioConfig(handle, audio_config) => {
                if self
                    .client_manager
                    .set_audio_config(handle, audio_config.clone())
                {
                    let status =
                        self.audio
                            .configure_peer(handle, audio_config, &self.audio_sender);
                    self.notify_audio_status(handle, status);
                    self.broadcast_client(handle);
                    self.save_config();
                }
            }
            FrontendRequest::EnumerateAudioDevices => match self.audio.enumerate_devices() {
                Ok(devices) => self.notify_frontend(FrontendEvent::AudioDevices(devices)),
                Err(error) => self.notify_frontend(FrontendEvent::Error(format!(
                    "Audio device enumeration failed: {error}"
                ))),
            },
            FrontendRequest::SaveConfiguration => self.save_config(),
            FrontendRequest::SetClipboardSharing(enabled) => {
                if self.clipboard_sharing != enabled {
                    self.clipboard_sharing = enabled;
                    if !enabled {
                        self.capture.cancel_clipboard_transfers();
                        self.emulation.cancel_clipboard_transfers();
                        self.file_transfer.withdraw();
                    }
                    self.save_config();
                    self.notify_frontend(FrontendEvent::ClipboardSharing(enabled));
                }
            }
            FrontendRequest::SetMonitorGridEnabled(enabled) => {
                self.set_monitor_grid_enabled(enabled);
            }
            FrontendRequest::SetNextScreenShortcut(shortcut) => {
                self.config.set_next_screen_shortcut(shortcut.clone());
                self.save_config();
                self.refresh_hotkeys();
                self.notify_frontend(FrontendEvent::NextScreenShortcut(shortcut));
            }
            FrontendRequest::SetClientSwitchShortcut(handle, shortcut) => {
                if self.client_manager.set_switch_shortcut(handle, shortcut) {
                    self.broadcast_client(handle);
                    self.save_config();
                    self.refresh_hotkeys();
                }
            }
            FrontendRequest::ClipboardText(text) => self.share_local_clipboard_text(text),
            FrontendRequest::ClipboardImage(png_base64) => {
                self.share_local_clipboard_image(png_base64)
            }
            FrontendRequest::ClipboardFiles(paths) => self.share_local_clipboard_files(paths),
            FrontendRequest::DiscoverMonitors(handle) => self.discover_monitors(handle),
            FrontendRequest::UpdateMonitorGrid(grid) => self.update_monitor_grid(grid),
        }
    }

    fn rebuild_active_client_captures(&self) {
        for handle in self.client_manager.active_clients() {
            self.capture.replace_points(
                handle,
                self.capture_points_for_client(handle),
                CaptureType::Default,
            );
        }
    }

    fn refresh_hotkeys(&self) {
        let mut bindings = Vec::new();
        if let Some(shortcut) = self.config.next_screen_shortcut() {
            bindings.push(HotkeyBinding {
                shortcut,
                description: "Switch to next device".to_owned(),
                action: HotkeyAction::Next,
            });
        }
        for (handle, client, _) in self.client_manager.get_client_states() {
            if let Some(shortcut) = client.switch_shortcut {
                if !shortcut.trim().is_empty() {
                    let name = client
                        .hostname
                        .unwrap_or_else(|| format!("device {handle}"));
                    bindings.push(HotkeyBinding {
                        shortcut,
                        description: format!("Switch to {name}"),
                        action: HotkeyAction::Client(handle),
                    });
                }
            }
        }
        self.hotkeys.replace_bindings(bindings);
    }

    fn handle_hotkey(&mut self, action: HotkeyAction) {
        let target = match action {
            HotkeyAction::RegistrationFailed {
                shortcut,
                description,
                error,
            } => {
                self.notify_frontend(FrontendEvent::Error(format!(
                    "Could not register shortcut {shortcut:?} for {description}: {error}"
                )));
                return;
            }
            HotkeyAction::Next => {
                let active = self
                    .client_manager
                    .get_client_states()
                    .into_iter()
                    .filter_map(|(handle, _, state)| state.active.then_some(handle))
                    .collect::<Vec<_>>();
                if active.is_empty() {
                    return;
                }
                let next = self
                    .focused_client
                    .and_then(|current| active.iter().position(|handle| *handle == current))
                    .map_or(0, |index| (index + 1) % active.len());
                active[next]
            }
            HotkeyAction::Client(handle) => {
                if !self
                    .client_manager
                    .get_state(handle)
                    .is_some_and(|(_, state)| state.active)
                {
                    log::debug!("shortcut target {handle} is not enabled");
                    return;
                }
                handle
            }
        };
        if self.focused_client == Some(target) {
            return;
        }
        log::info!("switching to device {target} from shortcut");
        self.capture.jump_to(target);
    }

    fn set_monitor_grid_enabled(&mut self, enabled: bool) {
        if self.monitor_grid_enabled == enabled {
            return;
        }
        self.monitor_grid_enabled = enabled;
        if enabled {
            if let Some(grid) = self.monitor_grid.as_ref() {
                self.grid_reassembler.observe_applied(grid);
            }
        }
        let active_grid = if enabled {
            self.monitor_grid.clone()
        } else {
            self.grid_senders.clear();
            self.incoming_grid_senders.clear();
            self.catalog_senders.clear();
            self.incoming_catalog_senders.clear();
            self.catalog_reassemblers.clear();
            self.grid_reassembler = GridSnapshotReassembler::default();
            None
        };
        self.capture
            .set_monitor_grid(active_grid, self.public_key_fingerprint.clone());
        if enabled {
            self.update_local_monitor_grid();
        }
        self.rebuild_active_client_captures();
        self.announce_local_grid_capabilities();
        self.save_config();
        self.notify_frontend(FrontendEvent::MonitorGridEnabled(enabled));
    }

    fn capture_points_for_client(&self, handle: ClientHandle) -> Vec<CapturePoint> {
        let Some((config, state)) = self.client_manager.get_state(handle) else {
            return Vec::new();
        };
        if !self.monitor_grid_enabled
            || !can_route_monitor_grid(
                self.local_capture_grid_support.unwrap_or(false),
                self.local_emulation_grid_support.unwrap_or(false),
                self.client_manager.supports_monitor_grid(handle),
                self.is_authorized_grid_peer(handle),
            )
        {
            return vec![CapturePoint::directional(capture_position(config.pos))];
        }
        let (Some(peer_fingerprint), Some(_), true) =
            (state.peer_fingerprint, state.active_addr, state.alive)
        else {
            return Vec::new();
        };
        let Some(grid) = self.monitor_grid.as_ref() else {
            return Vec::new();
        };
        let available_catalogs = self
            .remote_monitor_catalogs
            .iter()
            .map(|(owner, monitors)| {
                (
                    owner.clone(),
                    monitors.iter().map(|monitor| monitor.id.clone()).collect(),
                )
            })
            .collect::<HashMap<String, HashSet<MonitorId>>>();
        let local_outputs = self
            .local_monitor_catalog
            .iter()
            .map(|monitor| monitor.id.clone())
            .collect::<HashSet<_>>();
        let mut points = Vec::new();
        for source in &grid.entries {
            if source.owner_fingerprint != self.public_key_fingerprint
                || !local_outputs.contains(&source.monitor_id)
            {
                continue;
            }
            for edge in [
                Position::Left,
                Position::Right,
                Position::Top,
                Position::Bottom,
            ] {
                let Some(target) = crate::monitor_grid::route_available(
                    grid,
                    &available_catalogs,
                    &self.public_key_fingerprint,
                    &source.monitor_id,
                    edge,
                ) else {
                    continue;
                };
                if target.owner_fingerprint == peer_fingerprint {
                    let point = CapturePoint {
                        monitor_id: Some(source.monitor_id.clone()),
                        edge: capture_position(edge),
                    };
                    if !points.contains(&point) {
                        points.push(point);
                    }
                }
            }
        }
        points
    }

    fn discover_monitors(&mut self, handle: ClientHandle) {
        if !self.monitor_grid_enabled {
            return;
        }
        if self.client_manager.get_state(handle).is_none() {
            self.notify_frontend(FrontendEvent::NoSuchClient(handle));
            return;
        }
        self.capture.discover_monitors(handle);
    }

    fn update_monitor_grid(&mut self, proposed: MonitorGrid) {
        if !self.monitor_grid_enabled {
            return;
        }
        if let Err(error) = proposed.validate() {
            self.notify_frontend(FrontendEvent::Error(format!(
                "invalid monitor grid: {error}"
            )));
            return;
        }
        let revision = self
            .monitor_grid
            .as_ref()
            .map_or(1, |grid| grid.revision.saturating_add(1));
        let grid = match MonitorGrid::new(
            revision,
            self.public_key_fingerprint.clone(),
            proposed.entries,
        ) {
            Ok(grid) => grid,
            Err(error) => {
                self.notify_frontend(FrontendEvent::Error(format!(
                    "invalid monitor grid: {error}"
                )));
                return;
            }
        };
        self.apply_monitor_grid(grid, None);
    }

    fn apply_monitor_grid(&mut self, grid: MonitorGrid, source: Option<ClientHandle>) {
        if !self.monitor_grid_enabled {
            return;
        }
        self.grid_reassembler.observe_applied(&grid);
        self.monitor_grid = Some(grid.clone());
        self.capture
            .set_monitor_grid(Some(grid.clone()), self.public_key_fingerprint.clone());
        self.rebuild_active_client_captures();
        self.config.set_monitor_grid(grid.clone());
        self.save_config();
        self.notify_frontend(FrontendEvent::MonitorGridUpdated(grid));
        for handle in self.client_manager.registered_clients() {
            if Some(handle) != source && self.client_manager.supports_monitor_grid(handle) {
                self.send_grid_snapshot(handle);
            }
        }
        let incoming = self
            .incoming_fingerprints
            .iter()
            .filter(|(_, fingerprint)| {
                self.peer_capabilities
                    .get(fingerprint.as_str())
                    .is_some_and(|version| *version >= 1)
            })
            .map(|(addr, _)| *addr)
            .collect::<Vec<_>>();
        for addr in incoming {
            self.send_grid_snapshot_to_addr(addr);
        }
    }

    fn send_grid_snapshot(&mut self, handle: ClientHandle) {
        let Some(grid) = self.monitor_grid.as_ref() else {
            return;
        };
        let Ok(sender) = GridSnapshotSender::new(grid) else {
            self.notify_frontend(FrontendEvent::Error(
                "monitor grid is too large to sync".into(),
            ));
            return;
        };
        let chunks = sender.pending_chunks();
        self.grid_senders.insert(handle, sender);
        for chunk in chunks {
            self.capture.send_proto(handle, chunk);
        }
    }

    fn retry_grid_snapshots(&mut self) {
        let retries = self
            .grid_senders
            .iter()
            .map(|(handle, sender)| (*handle, sender.retry_unacknowledged()))
            .collect::<Vec<_>>();
        for (handle, chunks) in retries {
            for chunk in chunks {
                self.capture.send_proto(handle, chunk);
            }
        }
        let retries = self
            .incoming_grid_senders
            .iter()
            .map(|(addr, sender)| (*addr, sender.retry_unacknowledged()))
            .collect::<Vec<_>>();
        for (addr, chunks) in retries {
            for chunk in chunks {
                self.emulation.send_proto(addr, chunk);
            }
        }
        let retries = self
            .catalog_senders
            .iter()
            .map(|(handle, sender)| (*handle, sender.retry_unacknowledged()))
            .collect::<Vec<_>>();
        for (handle, chunks) in retries {
            for chunk in chunks {
                self.capture.send_proto(handle, chunk);
            }
        }
        let retries = self
            .incoming_catalog_senders
            .iter()
            .map(|(addr, sender)| (*addr, sender.retry_unacknowledged()))
            .collect::<Vec<_>>();
        for (addr, chunks) in retries {
            for chunk in chunks {
                self.emulation.send_proto(addr, chunk);
            }
        }
    }

    fn send_local_catalog(&mut self, handle: ClientHandle) {
        let transfer_id = uuid::Uuid::new_v4().as_u128() as u32;
        let sender = match MonitorCatalogSender::new(
            self.local_catalog_revision,
            transfer_id,
            &self.local_monitor_catalog,
        ) {
            Ok(sender) => sender,
            Err(error) => {
                log::warn!("could not send local monitor catalog: {error}");
                return;
            }
        };
        let chunks = sender.pending_chunks();
        self.catalog_senders.insert(handle, sender);
        for event in chunks {
            self.capture.send_proto(handle, event);
        }
    }

    fn local_monitor_grid_version(&self) -> Option<u8> {
        if !self.monitor_grid_enabled {
            return Some(0);
        }
        Some(
            if self.local_capture_grid_support? && self.local_emulation_grid_support? {
                1
            } else {
                0
            },
        )
    }

    fn send_local_grid_capability_to_client(&mut self, handle: ClientHandle) {
        let authorized = self.is_authorized_grid_peer(handle);
        let version = if authorized {
            let Some(version) = self.local_monitor_grid_version() else {
                return;
            };
            version
        } else {
            0
        };
        self.capture.send_proto(
            handle,
            lan_mouse_proto::ProtoEvent::MonitorGridCapabilities { version },
        );
        if authorized && version == 1 && self.client_manager.supports_monitor_grid(handle) {
            self.send_grid_snapshot(handle);
            self.send_local_catalog(handle);
        }
    }

    fn send_local_grid_capability_to_addr(&mut self, addr: SocketAddr) {
        let Some(fingerprint) = self.incoming_fingerprints.get(&addr) else {
            return;
        };
        let authorized = is_authorized_grid_fingerprint(
            &self.authorized_keys.read().expect("lock"),
            fingerprint,
        );
        let version = if authorized {
            let Some(version) = self.local_monitor_grid_version() else {
                return;
            };
            version
        } else {
            0
        };
        self.emulation.send_proto(
            addr,
            lan_mouse_proto::ProtoEvent::MonitorGridCapabilities { version },
        );
        if authorized
            && version == 1
            && self
                .peer_capabilities
                .get(fingerprint)
                .is_some_and(|peer| *peer >= 1)
        {
            self.send_grid_snapshot_to_addr(addr);
            self.send_local_catalog_to_addr(addr);
        }
    }

    fn announce_local_grid_capabilities(&mut self) {
        if self.local_monitor_grid_version().is_none() {
            return;
        }
        let handles = self
            .client_manager
            .registered_clients()
            .into_iter()
            .filter(|handle| {
                self.client_manager
                    .get_state(*handle)
                    .is_some_and(|(_, state)| state.active_addr.is_some())
            })
            .collect::<Vec<_>>();
        for handle in handles {
            self.send_local_grid_capability_to_client(handle);
        }
        let addrs = self
            .incoming_fingerprints
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for addr in addrs {
            self.send_local_grid_capability_to_addr(addr);
        }
    }

    fn is_authorized_grid_peer(&self, handle: ClientHandle) -> bool {
        let Some(fingerprint) = self
            .client_manager
            .get_state(handle)
            .and_then(|(_, state)| state.peer_fingerprint)
        else {
            return false;
        };
        is_authorized_grid_fingerprint(&self.authorized_keys.read().expect("lock"), &fingerprint)
    }

    fn refresh_grid_authorization(&mut self) {
        let handles = self.client_manager.registered_clients();
        for handle in handles {
            if self.is_authorized_grid_peer(handle) {
                self.send_local_grid_capability_to_client(handle);
                continue;
            }
            self.client_manager.set_monitor_grid_version(handle, None);
            self.grid_senders.remove(&handle);
            self.catalog_senders.remove(&handle);
            if let Some(fingerprint) = self
                .client_manager
                .get_state(handle)
                .and_then(|(_, state)| state.peer_fingerprint)
            {
                self.catalog_reassemblers.remove(&fingerprint);
                if self.remote_monitor_catalogs.remove(&fingerprint).is_some() {
                    self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                        owner_fingerprint: fingerprint,
                        monitors: Vec::new(),
                    });
                }
            }
        }

        let peers = self
            .incoming_fingerprints
            .iter()
            .map(|(addr, fingerprint)| (*addr, fingerprint.clone()))
            .collect::<Vec<_>>();
        for (addr, fingerprint) in peers {
            if is_authorized_grid_fingerprint(
                &self.authorized_keys.read().expect("lock"),
                &fingerprint,
            ) {
                self.send_local_grid_capability_to_addr(addr);
                continue;
            }
            self.peer_capabilities.remove(&fingerprint);
            self.catalog_reassemblers.remove(&fingerprint);
            if self.remote_monitor_catalogs.remove(&fingerprint).is_some() {
                self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                    owner_fingerprint: fingerprint.clone(),
                    monitors: Vec::new(),
                });
            }
            self.send_local_grid_capability_to_addr(addr);
        }
        self.rebuild_active_client_captures();
    }

    fn send_local_catalog_to_addr(&mut self, addr: SocketAddr) {
        let transfer_id = uuid::Uuid::new_v4().as_u128() as u32;
        let sender = match MonitorCatalogSender::new(
            self.local_catalog_revision,
            transfer_id,
            &self.local_monitor_catalog,
        ) {
            Ok(sender) => sender,
            Err(error) => {
                log::warn!("could not send local monitor catalog to {addr}: {error}");
                return;
            }
        };
        let chunks = sender.pending_chunks();
        self.incoming_catalog_senders.insert(addr, sender);
        for event in chunks {
            self.emulation.send_proto(addr, event);
        }
    }

    fn send_grid_snapshot_to_addr(&mut self, addr: SocketAddr) {
        let Some(grid) = self.monitor_grid.as_ref() else {
            return;
        };
        let Ok(sender) = GridSnapshotSender::new(grid) else {
            return;
        };
        let chunks = sender.pending_chunks();
        self.incoming_grid_senders.insert(addr, sender);
        for chunk in chunks {
            self.emulation.send_proto(addr, chunk);
        }
    }

    fn handle_peer_protocol(&mut self, handle: ClientHandle, event: lan_mouse_proto::ProtoEvent) {
        use lan_mouse_proto::ProtoEvent;
        if is_monitor_grid_protocol(&event) && !self.is_authorized_grid_peer(handle) {
            self.client_manager.set_monitor_grid_version(handle, None);
            self.rebuild_active_client_captures();
            log::debug!("ignoring monitor-grid data from an unauthorized peer");
            return;
        }
        match event {
            ProtoEvent::MonitorGridCapabilities { version } => {
                self.client_manager
                    .set_monitor_grid_version(handle, Some(version));
                self.broadcast_client(handle);
                self.send_local_grid_capability_to_client(handle);
            }
            ProtoEvent::MonitorCatalogRequest => {
                if self.local_monitor_grid_version() == Some(1)
                    && self.client_manager.supports_monitor_grid(handle)
                {
                    self.send_local_catalog(handle);
                }
            }
            event @ ProtoEvent::MonitorCatalogChunk { .. } => {
                if self.local_monitor_grid_version() != Some(1) {
                    return;
                }
                let Some(fingerprint) = self
                    .client_manager
                    .get_state(handle)
                    .and_then(|(_, state)| state.peer_fingerprint)
                else {
                    return;
                };
                let reassembler = self
                    .catalog_reassemblers
                    .entry(fingerprint.clone())
                    .or_default();
                match reassembler.push(event) {
                    Ok(Some(MonitorCatalogUpdate::Applied {
                        revision,
                        transfer_id,
                        monitors,
                    })) => {
                        self.capture.send_proto(
                            handle,
                            ProtoEvent::MonitorCatalogAck {
                                revision,
                                transfer_id,
                            },
                        );
                        self.remote_monitor_catalogs
                            .insert(fingerprint.clone(), monitors.clone());
                        self.rebuild_active_client_captures();
                        self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                            owner_fingerprint: fingerprint,
                            monitors,
                        });
                    }
                    Ok(Some(MonitorCatalogUpdate::Stale {
                        revision,
                        transfer_id,
                    })) => self.capture.send_proto(
                        handle,
                        ProtoEvent::MonitorCatalogAck {
                            revision,
                            transfer_id,
                        },
                    ),
                    Ok(None) => {}
                    Err(error) => log::debug!("ignoring invalid monitor catalog: {error}"),
                }
            }
            ProtoEvent::MonitorCatalogAck {
                revision,
                transfer_id,
            } => {
                if self
                    .catalog_senders
                    .get_mut(&handle)
                    .is_some_and(|sender| sender.acknowledge(revision, transfer_id))
                {
                    self.catalog_senders.remove(&handle);
                }
            }
            event @ ProtoEvent::GridSnapshotChunk { .. } => {
                if self.local_monitor_grid_version() != Some(1) {
                    return;
                }
                match self.grid_reassembler.push(event) {
                    Ok(Some(GridSnapshotUpdate::Applied(grid))) => {
                        self.capture.send_proto(
                            handle,
                            ProtoEvent::GridSnapshotAck {
                                revision: grid.revision,
                                origin_fingerprint: grid.origin_fingerprint.clone(),
                            },
                        );
                        self.apply_monitor_grid(grid, Some(handle));
                    }
                    Ok(Some(GridSnapshotUpdate::Stale {
                        revision,
                        origin_fingerprint,
                    })) => self.capture.send_proto(
                        handle,
                        ProtoEvent::GridSnapshotAck {
                            revision,
                            origin_fingerprint,
                        },
                    ),
                    Ok(None) => {}
                    Err(error) => log::debug!("ignoring invalid monitor grid snapshot: {error}"),
                }
            }
            ProtoEvent::GridSnapshotAck {
                revision,
                origin_fingerprint,
            } => {
                if let Some(sender) = self.grid_senders.get_mut(&handle) {
                    if sender.acknowledge(revision, &origin_fingerprint)
                        && sender.pending_chunks().is_empty()
                    {
                        self.grid_senders.remove(&handle);
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_incoming_peer_protocol(
        &mut self,
        addr: SocketAddr,
        fingerprint: String,
        event: lan_mouse_proto::ProtoEvent,
    ) {
        use lan_mouse_proto::ProtoEvent;
        if is_monitor_grid_protocol(&event)
            && !is_authorized_grid_fingerprint(
                &self.authorized_keys.read().expect("lock"),
                &fingerprint,
            )
        {
            log::debug!("ignoring monitor-grid data from an unauthorized peer");
            return;
        }
        if is_monitor_grid_protocol(&event) {
            self.incoming_fingerprints.insert(addr, fingerprint.clone());
        }
        match event {
            ProtoEvent::MonitorGridCapabilities { version } => {
                self.peer_capabilities.insert(fingerprint.clone(), version);
                self.send_local_grid_capability_to_addr(addr);
            }
            ProtoEvent::MonitorCatalogRequest => {
                if self.local_monitor_grid_version() == Some(1)
                    && self
                        .peer_capabilities
                        .get(&fingerprint)
                        .is_some_and(|version| *version >= 1)
                {
                    self.send_local_catalog_to_addr(addr);
                }
            }
            event @ ProtoEvent::MonitorCatalogChunk { .. } => {
                if self.local_monitor_grid_version() != Some(1) {
                    return;
                }
                let reassembler = self
                    .catalog_reassemblers
                    .entry(fingerprint.clone())
                    .or_default();
                match reassembler.push(event) {
                    Ok(Some(MonitorCatalogUpdate::Applied {
                        revision,
                        transfer_id,
                        monitors,
                    })) => {
                        self.emulation.send_proto(
                            addr,
                            ProtoEvent::MonitorCatalogAck {
                                revision,
                                transfer_id,
                            },
                        );
                        self.remote_monitor_catalogs
                            .insert(fingerprint.clone(), monitors.clone());
                        self.rebuild_active_client_captures();
                        self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                            owner_fingerprint: fingerprint,
                            monitors,
                        });
                    }
                    Ok(Some(MonitorCatalogUpdate::Stale {
                        revision,
                        transfer_id,
                    })) => self.emulation.send_proto(
                        addr,
                        ProtoEvent::MonitorCatalogAck {
                            revision,
                            transfer_id,
                        },
                    ),
                    Ok(None) => {}
                    Err(error) => log::debug!("ignoring invalid monitor catalog: {error}"),
                }
            }
            ProtoEvent::MonitorCatalogAck {
                revision,
                transfer_id,
            } => {
                if self
                    .incoming_catalog_senders
                    .get_mut(&addr)
                    .is_some_and(|sender| sender.acknowledge(revision, transfer_id))
                {
                    self.incoming_catalog_senders.remove(&addr);
                }
            }
            event @ ProtoEvent::GridSnapshotChunk { .. } => {
                if self.local_monitor_grid_version() != Some(1) {
                    return;
                }
                match self.grid_reassembler.push(event) {
                    Ok(Some(GridSnapshotUpdate::Applied(grid))) => {
                        self.emulation.send_proto(
                            addr,
                            ProtoEvent::GridSnapshotAck {
                                revision: grid.revision,
                                origin_fingerprint: grid.origin_fingerprint.clone(),
                            },
                        );
                        self.apply_monitor_grid(grid, None);
                    }
                    Ok(Some(GridSnapshotUpdate::Stale {
                        revision,
                        origin_fingerprint,
                    })) => self.emulation.send_proto(
                        addr,
                        ProtoEvent::GridSnapshotAck {
                            revision,
                            origin_fingerprint,
                        },
                    ),
                    Ok(None) => {}
                    Err(error) => log::debug!("ignoring invalid monitor grid snapshot: {error}"),
                }
            }
            ProtoEvent::GridSnapshotAck {
                revision,
                origin_fingerprint,
            } => {
                if let Some(sender) = self.incoming_grid_senders.get_mut(&addr) {
                    if sender.acknowledge(revision, &origin_fingerprint)
                        && sender.pending_chunks().is_empty()
                    {
                        self.incoming_grid_senders.remove(&addr);
                    }
                }
            }
            _ => {}
        }
    }

    fn save_config(&mut self) {
        let clients = self.client_manager.clients();
        let clients = clients
            .into_iter()
            .map(|(c, s)| ConfigClient {
                ips: HashSet::from_iter(c.fix_ips),
                hostname: c.hostname,
                port: c.port,
                pos: c.pos,
                active: s.active,
                enter_hook: c.cmd,
                leave_hook: c.leave_cmd,
                keyboard_layout: c.keyboard_layout,
                audio: c.audio,
                switch_shortcut: c.switch_shortcut,
            })
            .collect();
        self.config.set_clients(clients);
        if let Some(grid) = self.monitor_grid.clone() {
            self.config.set_monitor_grid(grid);
        } else {
            self.config.clear_monitor_grid();
        }
        let authorized_keys = self.authorized_keys.read().expect("lock").clone();
        self.config.set_authorized_keys(authorized_keys);
        self.config.set_clipboard_sharing(self.clipboard_sharing);
        self.config
            .set_monitor_grid_enabled(self.monitor_grid_enabled);
        let next_screen_shortcut = self.config.next_screen_shortcut();
        self.config.set_next_screen_shortcut(next_screen_shortcut);
        if let Err(e) = self.config.write_back() {
            log::warn!("failed to write config: {e}");
        }
    }

    fn handle_config_change(&mut self) {
        self.focused_client = None;
        for h in self.client_manager.registered_clients() {
            self.remove_client(h);
        }
        for c in self.config.clients() {
            let handle = self.client_manager.add_with_config(c);
            if let Some((client, _)) = self.client_manager.get_state(handle) {
                self.audio.register_peer(handle, client.audio.clone());
                if client.audio.mode != AudioMode::Off {
                    self.audio
                        .announce_peer(handle, client.audio, &self.audio_sender);
                    self.resolve(handle);
                }
            }
            log::info!("added client {handle}");
            let (c, s) = self.client_manager.get_state(handle).unwrap();
            if s.active {
                self.client_manager.deactivate_client(handle);
                self.activate_client(handle);
            }
            self.notify_frontend(FrontendEvent::Created(handle, c, s));
        }
        let release_bind = self.config.release_bind();
        self.capture.set_release_bind(release_bind);
        let clipboard_sharing = self.config.clipboard_sharing();
        if self.clipboard_sharing && !clipboard_sharing {
            self.capture.cancel_clipboard_transfers();
            self.emulation.cancel_clipboard_transfers();
            self.file_transfer.withdraw();
        }
        self.clipboard_sharing = clipboard_sharing;
        let monitor_grid_enabled = self.config.monitor_grid_enabled();
        if monitor_grid_enabled != self.monitor_grid_enabled {
            self.monitor_grid_enabled = monitor_grid_enabled;
            if monitor_grid_enabled {
                if let Some(grid) = self.monitor_grid.as_ref() {
                    self.grid_reassembler.observe_applied(grid);
                }
            }
            let active_grid = if monitor_grid_enabled {
                self.monitor_grid.clone()
            } else {
                self.grid_senders.clear();
                self.incoming_grid_senders.clear();
                self.catalog_senders.clear();
                self.incoming_catalog_senders.clear();
                self.catalog_reassemblers.clear();
                self.grid_reassembler = GridSnapshotReassembler::default();
                None
            };
            self.capture
                .set_monitor_grid(active_grid, self.public_key_fingerprint.clone());
            self.rebuild_active_client_captures();
            self.announce_local_grid_capabilities();
        }
        let monitor_grid = self.config.monitor_grid();
        if monitor_grid != self.monitor_grid {
            if let Some(grid) = monitor_grid.as_ref() {
                self.grid_reassembler.observe_applied(grid);
            }
            self.monitor_grid = monitor_grid.clone();
            self.capture.set_monitor_grid(
                if self.monitor_grid_enabled {
                    monitor_grid
                } else {
                    None
                },
                self.public_key_fingerprint.clone(),
            );
            self.rebuild_active_client_captures();
        }
        let authorized_keys = self.config.authorized_fingerprints();
        self.authorized_keys
            .write()
            .unwrap()
            .clone_from(&authorized_keys);
        self.refresh_grid_authorization();
        if self.monitor_grid_enabled {
            self.update_local_monitor_grid();
        }
        self.refresh_hotkeys();
        self.sync_frontend();
    }

    async fn handle_frontend_pending(&mut self) {
        while let Some(event) = self.pending_frontend_events.pop_front() {
            self.frontend_listener.broadcast(event).await;
        }
    }

    fn handle_emulation_event(&mut self, event: EmulationEvent) {
        match event {
            EmulationEvent::MonitorGridSupport(supported) => {
                self.local_emulation_grid_support = Some(supported);
                self.announce_local_grid_capabilities();
                self.rebuild_active_client_captures();
            }
            EmulationEvent::ConnectionAttempt { fingerprint } => {
                self.notify_frontend(FrontendEvent::ConnectionAttempt { fingerprint });
            }
            EmulationEvent::Entered {
                addr,
                pos,
                fingerprint,
            } => {
                // check if already registered
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, pos, fingerprint.clone(), None);
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos,
                    });
                } else {
                    self.update_incoming(addr, pos, fingerprint, None);
                }
            }
            EmulationEvent::EnteredMonitor {
                addr,
                monitor_id,
                edge,
                fingerprint,
            } => {
                if !self.incoming_conns.contains(&addr) {
                    self.add_incoming(addr, edge, fingerprint.clone(), Some(monitor_id));
                    self.notify_frontend(FrontendEvent::DeviceEntered {
                        fingerprint,
                        addr,
                        pos: edge,
                    });
                } else {
                    self.update_incoming(addr, edge, fingerprint, Some(monitor_id));
                }
            }
            EmulationEvent::Disconnected { addr } => {
                if let Some(fingerprint) = self.incoming_fingerprints.remove(&addr) {
                    self.peer_capabilities.remove(&fingerprint);
                    self.remote_monitor_catalogs.remove(&fingerprint);
                    self.catalog_reassemblers.remove(&fingerprint);
                }
                self.incoming_grid_senders.remove(&addr);
                self.incoming_catalog_senders.remove(&addr);
                if let Some(handle) = self.incoming_audio_peers.remove(&addr) {
                    self.disconnect_audio_if_idle(handle);
                }
                if let Some(addr) = self.remove_incoming(addr) {
                    self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
                }
            }
            EmulationEvent::PortChanged(port) => match port {
                Ok(port) => {
                    self.port = port;
                    self.file_transfer.listen(port);
                    self.notify_frontend(FrontendEvent::PortChanged(port, None));
                }
                Err(e) => self
                    .notify_frontend(FrontendEvent::PortChanged(self.port, Some(format!("{e}")))),
            },
            EmulationEvent::EmulationDisabled => {
                self.emulation_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::EmulationEnabled => {
                self.emulation_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
            }
            EmulationEvent::ReleaseNotify => self.capture.release(),
            EmulationEvent::Connected { addr, fingerprint } => {
                self.incoming_fingerprints.insert(addr, fingerprint.clone());
                self.send_local_grid_capability_to_addr(addr);
                if self.is_authorized_fingerprint(&fingerprint) {
                    if let Some(handle) = self.client_manager.get_audio_client_for_ip(addr.ip()) {
                        self.incoming_audio_peers.insert(addr, handle);
                        if let Some((client, _)) = self.client_manager.get_state(handle) {
                            if client.audio.mode != AudioMode::Off {
                                self.audio
                                    .announce_peer(handle, client.audio, &self.audio_sender);
                            }
                        }
                    }
                }
                self.notify_frontend(FrontendEvent::DeviceConnected { addr, fingerprint });
            }
            EmulationEvent::PeerHello { addr, commit } => {
                // Map the peer's source addr back to its client handle
                // and stamp the commit. Skip if we don't have an
                // outgoing client configured for this peer (incoming-
                // only setup) — there's nowhere to display the version
                // in that case anyway.
                if let Some(handle) = self.client_manager.get_client(addr) {
                    self.client_manager.set_peer_commit(handle, Some(commit));
                    self.broadcast_client(handle);
                }
            }
            EmulationEvent::Clipboard {
                addr,
                update_id,
                payload,
            } => {
                log::trace!("clipboard update received from {addr}");
                self.apply_remote_clipboard(update_id, payload);
            }
            EmulationEvent::PeerProtocol {
                addr,
                fingerprint,
                event,
            } => self.handle_incoming_peer_protocol(addr, fingerprint, event),
            EmulationEvent::Audio {
                addr,
                fingerprint,
                message,
            } => {
                self.handle_incoming_audio(addr, &fingerprint, message);
            }
        }
    }

    fn handle_capture_event(&mut self, event: ICaptureEvent) {
        match event {
            ICaptureEvent::CaptureBegin(handle) => {
                // we entered the capture zone for an incoming connection
                // => notify it that its capture should be released
                if let Some(incoming) = self.incoming_conn_info.get(&handle) {
                    self.emulation.send_leave_event(incoming.addr);
                }
            }
            ICaptureEvent::CaptureDisabled => {
                self.capture_status = Status::Disabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::CaptureEnabled => {
                self.capture_status = Status::Enabled;
                self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
            }
            ICaptureEvent::ClientEntered(handle) => {
                log::info!("entering client {handle} ...");
                self.focused_client = Some(handle);
                self.spawn_hook_command(handle, HookKind::Enter);
            }
            ICaptureEvent::ClientLeft(handle) => {
                log::info!("leaving client {handle} ...");
                if self.focused_client == Some(handle) {
                    self.focused_client = None;
                }
                self.spawn_hook_command(handle, HookKind::Leave);
            }
            ICaptureEvent::Clipboard { update_id, payload } => {
                self.apply_remote_clipboard(update_id, payload);
            }
            ICaptureEvent::LocalMonitorCatalog {
                monitors,
                supports_monitor_grid,
            } => {
                self.local_capture_grid_support = Some(supports_monitor_grid);
                if self.local_monitor_catalog != monitors {
                    self.local_catalog_revision = self.local_catalog_revision.saturating_add(1);
                }
                self.local_monitor_catalog = monitors.clone();
                self.notify_frontend(FrontendEvent::LocalMonitorCatalog(monitors));
                self.update_local_monitor_grid();
                self.broadcast_local_monitor_catalog();
                self.announce_local_grid_capabilities();
                self.rebuild_active_client_captures();
            }
            ICaptureEvent::PeerConnected(handle) => {
                if let Some(fingerprint) = self
                    .client_manager
                    .get_state(handle)
                    .and_then(|(_, state)| state.peer_fingerprint)
                {
                    self.client_peer_fingerprints.insert(handle, fingerprint);
                }
                self.send_local_grid_capability_to_client(handle);
            }
            ICaptureEvent::PeerDisconnected { handle } => {
                self.grid_senders.remove(&handle);
                self.catalog_senders.remove(&handle);
                self.clear_disconnected_remote_catalog(handle);
                self.rebuild_active_client_captures();
                self.broadcast_client(handle);
                self.disconnect_audio_if_idle(handle);
            }
            ICaptureEvent::PeerStatus(handle, changed) => {
                if changed {
                    self.rebuild_active_client_captures();
                }
                self.broadcast_client(handle);
            }
            ICaptureEvent::PeerProtocol { handle, event } => {
                self.handle_peer_protocol(handle, event);
            }
            ICaptureEvent::Audio { handle, message } => {
                self.handle_outgoing_audio(handle, message);
            }
        }
    }

    fn update_local_monitor_grid(&mut self) {
        if self.local_monitor_catalog.is_empty() {
            return;
        }
        let native_entries =
            local_grid_entries(&self.public_key_fingerprint, &self.local_monitor_catalog);
        let Some(current) = self.monitor_grid.as_ref() else {
            if let Ok(grid) =
                MonitorGrid::new(1, self.public_key_fingerprint.clone(), native_entries)
            {
                self.apply_monitor_grid(grid, None);
            }
            return;
        };

        let Ok((reconciled, changed)) =
            current.reconcile_owner_entries(&self.public_key_fingerprint, native_entries)
        else {
            log::warn!("could not reconcile the local monitor catalog with the saved grid");
            return;
        };
        if changed {
            let revision = current.revision.saturating_add(1);
            if let Ok(grid) = MonitorGrid::new(
                revision,
                self.public_key_fingerprint.clone(),
                reconciled.entries,
            ) {
                self.apply_monitor_grid(grid, None);
            }
        }
    }

    fn broadcast_local_monitor_catalog(&mut self) {
        let handles = self
            .client_manager
            .registered_clients()
            .into_iter()
            .filter(|handle| {
                self.local_monitor_grid_version() == Some(1)
                    && self.client_manager.supports_monitor_grid(*handle)
                    && self.is_authorized_grid_peer(*handle)
                    && self
                        .client_manager
                        .get_state(*handle)
                        .is_some_and(|(_, state)| state.active_addr.is_some())
            })
            .collect::<Vec<_>>();
        for handle in handles {
            self.send_local_catalog(handle);
        }
        let incoming = self
            .incoming_fingerprints
            .iter()
            .filter(|(_, fingerprint)| {
                self.local_monitor_grid_version() == Some(1)
                    && self
                        .peer_capabilities
                        .get(fingerprint.as_str())
                        .is_some_and(|version| *version >= 1)
            })
            .map(|(addr, _)| *addr)
            .collect::<Vec<_>>();
        for addr in incoming {
            self.send_local_catalog_to_addr(addr);
        }
    }

    fn clear_disconnected_remote_catalog(&mut self, handle: ClientHandle) {
        let Some(fingerprint) = self.client_peer_fingerprints.remove(&handle) else {
            return;
        };
        let still_connected = self.client_peer_fingerprints.iter().any(|(other, owner)| {
            owner == &fingerprint
                && self
                    .client_manager
                    .get_state(*other)
                    .is_some_and(|(_, state)| state.active_addr.is_some())
        });
        if !still_connected {
            self.remote_monitor_catalogs.remove(&fingerprint);
            self.catalog_reassemblers.remove(&fingerprint);
            self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                owner_fingerprint: fingerprint,
                monitors: Vec::new(),
            });
        }
    }
    fn handle_outgoing_audio(&mut self, handle: ClientHandle, message: AudioMessage) {
        let Some((client, _)) = self.client_manager.get_state(handle) else {
            log::debug!("ignoring audio from removed peer {handle}");
            return;
        };
        let previous = self.audio.status(handle);
        let status = self
            .audio
            .observe_message(handle, client.audio, message, &self.audio_sender);
        if previous.as_ref() != Some(&status) {
            self.notify_audio_status(handle, status);
        }
    }

    fn handle_incoming_audio(
        &mut self,
        addr: SocketAddr,
        fingerprint: &str,
        message: AudioMessage,
    ) {
        if !self.is_authorized_fingerprint(fingerprint) {
            log::warn!("dropping audio from unauthenticated DTLS peer {addr}");
            return;
        }
        let Some(handle) = self.client_manager.get_audio_client_for_ip(addr.ip()) else {
            log::debug!("ignoring audio from unconfigured or ambiguous peer {addr}");
            return;
        };
        self.incoming_audio_peers.insert(addr, handle);
        let Some((client, _)) = self.client_manager.get_state(handle) else {
            return;
        };
        let previous = self.audio.status(handle);
        let status = self
            .audio
            .observe_message(handle, client.audio, message, &self.audio_sender);
        if previous.as_ref() != Some(&status) {
            self.notify_audio_status(handle, status);
        }
    }

    fn is_authorized_fingerprint(&self, fingerprint: &str) -> bool {
        self.authorized_keys
            .read()
            .expect("lock")
            .contains_key(fingerprint)
    }

    fn notify_audio_status(&mut self, handle: ClientHandle, status: AudioPeerStatus) {
        self.notify_frontend(FrontendEvent::AudioPeerStatus { handle, status });
    }

    fn disconnect_audio_if_idle(&mut self, handle: ClientHandle) {
        let incoming_connection_remains = self
            .incoming_audio_peers
            .values()
            .any(|connected_handle| *connected_handle == handle);
        if incoming_connection_remains || self.client_manager.active_addr(handle).is_some() {
            return;
        }
        let status = self.audio.disconnect(handle);
        self.notify_audio_status(handle, status);
    }

    fn handle_resolver_event(&mut self, event: DnsEvent) {
        let handle = match event {
            DnsEvent::Resolving(handle) => {
                self.client_manager.set_resolving(handle, true);
                handle
            }
            DnsEvent::Resolved(handle, hostname, ips) => {
                self.client_manager.set_resolving(handle, false);
                if let Err(e) = &ips {
                    log::warn!("could not resolve {hostname}: {e}");
                }
                let ips = ips.unwrap_or_default();
                self.client_manager.set_dns_ips(handle, ips);
                if let Some((client, _)) = self.client_manager.get_state(handle) {
                    if client.audio.mode != AudioMode::Off {
                        self.audio
                            .announce_peer(handle, client.audio, &self.audio_sender);
                    }
                }
                handle
            }
        };
        self.broadcast_client(handle);
    }

    fn resolve(&self, handle: ClientHandle) {
        if let Some(hostname) = self.client_manager.get_hostname(handle) {
            self.resolver.resolve(handle, hostname);
        }
    }

    fn sync_frontend(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients.clone()));
        for (handle, client, _) in clients {
            let status = self.audio.status(handle).unwrap_or_else(|| {
                if client.audio.mode == AudioMode::Off {
                    AudioPeerStatus::Off
                } else {
                    AudioPeerStatus::WaitingForPeer
                }
            });
            self.notify_audio_status(handle, status);
        }
        match self.audio.enumerate_devices() {
            Ok(devices) => self.notify_frontend(FrontendEvent::AudioDevices(devices)),
            Err(error) => log::debug!("audio devices unavailable: {error}"),
        }
        self.notify_frontend(FrontendEvent::EmulationStatus(self.emulation_status));
        self.notify_frontend(FrontendEvent::CaptureStatus(self.capture_status));
        self.notify_frontend(FrontendEvent::ClipboardSharing(self.clipboard_sharing));
        self.notify_frontend(FrontendEvent::MonitorGridEnabled(self.monitor_grid_enabled));
        self.notify_frontend(FrontendEvent::NextScreenShortcut(
            self.config.next_screen_shortcut(),
        ));
        self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        self.notify_frontend(FrontendEvent::PublicKeyFingerprint(
            self.public_key_fingerprint.clone(),
        ));
        if let Some(grid) = self.monitor_grid.clone() {
            self.notify_frontend(FrontendEvent::MonitorGridUpdated(grid));
        }
        self.notify_frontend(FrontendEvent::LocalMonitorCatalog(
            self.local_monitor_catalog.clone(),
        ));
        let remote_catalogs = self
            .remote_monitor_catalogs
            .iter()
            .map(|(owner, monitors)| (owner.clone(), monitors.clone()))
            .collect::<Vec<_>>();
        for (owner_fingerprint, monitors) in remote_catalogs {
            self.notify_frontend(FrontendEvent::RemoteMonitorCatalog {
                owner_fingerprint,
                monitors,
            });
        }
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn share_local_clipboard_text(&mut self, text: String) {
        if !self.clipboard_sharing {
            return;
        }
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            log::debug!("ignoring oversized local clipboard text update");
            return;
        }
        self.file_transfer.withdraw();
        self.broadcast_local_clipboard(ClipboardPayload::Text(text));
    }

    fn share_local_clipboard_image(&mut self, png_base64: String) {
        log::debug!(
            "frontend shared clipboard image ({} base64 bytes)",
            png_base64.len()
        );
        if !self.clipboard_sharing || png_base64.len() > MAX_CLIPBOARD_IMAGE_BYTES.div_ceil(3) * 4 {
            return;
        }
        let Ok(png) = BASE64.decode(png_base64) else {
            return;
        };
        if png.len() > MAX_CLIPBOARD_IMAGE_BYTES || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return;
        }
        self.file_transfer.withdraw();
        self.broadcast_local_clipboard(ClipboardPayload::ImagePng(png));
    }

    fn share_local_clipboard_files(&mut self, paths: Vec<PathBuf>) {
        if !self.clipboard_sharing || paths.is_empty() {
            return;
        }
        log::debug!("frontend shared {} copied files", paths.len());
        let Some(announcement) = self.file_transfer.offer(paths) else {
            log::warn!("copied files are not shared: the file transfer listener is not running");
            return;
        };
        self.broadcast_local_clipboard(ClipboardPayload::FileOffer {
            announcement: announcement.encode(),
            source: None,
        });
    }

    fn broadcast_local_clipboard(&mut self, payload: ClipboardPayload) {
        self.clipboard_sequence = self.clipboard_sequence.wrapping_add(1).max(1);
        let mut update_id: ClipboardUpdateId = [0; 16];
        update_id[..8].copy_from_slice(&self.clipboard_origin);
        update_id[8..].copy_from_slice(&self.clipboard_sequence.to_be_bytes());
        self.capture.broadcast_clipboard(update_id, payload.clone());
        self.emulation.broadcast_clipboard(update_id, payload);
    }

    fn apply_remote_clipboard(&mut self, update_id: ClipboardUpdateId, payload: ClipboardPayload) {
        if !self.clipboard_sharing {
            return;
        }
        // Outgoing connections do not verify the peer certificate, so a file
        // offer is only accepted from a peer whose key is authorized here.
        if let ClipboardPayload::FileOffer { source, .. } = &payload {
            let authorized = source.as_ref().is_some_and(|source| {
                self.authorized_keys
                    .read()
                    .expect("lock")
                    .contains_key(&source.fingerprint)
            });
            if !authorized {
                log::warn!("ignoring file offer from an unauthorized peer");
                return;
            }
        }
        // the local clipboard is replaced, so files copied here are gone from it
        self.file_transfer.withdraw();
        match payload {
            ClipboardPayload::Text(text) => {
                self.notify_frontend(FrontendEvent::ClipboardUpdate { update_id, text });
            }
            ClipboardPayload::ImagePng(png) if png.len() <= MAX_CLIPBOARD_IMAGE_BYTES => {
                self.notify_frontend(FrontendEvent::ClipboardImageUpdate {
                    update_id,
                    png_base64: BASE64.encode(png),
                });
            }
            ClipboardPayload::ImagePng(_) => {}
            ClipboardPayload::FileOffer {
                announcement,
                source: Some(source),
            } => {
                let Ok(announcement) = FileOfferAnnouncement::decode(&announcement) else {
                    return;
                };
                log::debug!(
                    "peer {} offers {} copied items",
                    source.ip,
                    announcement.item_count
                );
                self.notify_frontend(FrontendEvent::ClipboardFileOffer {
                    update_id,
                    offer: RemoteFileOffer {
                        host: source.ip.to_string(),
                        addr: SocketAddr::new(source.ip, announcement.port),
                        fingerprint: source.fingerprint,
                        token: announcement.token,
                        item_count: announcement.item_count,
                        names: announcement.names,
                    },
                });
            }
            ClipboardPayload::FileOffer { source: None, .. } => {}
        }
    }

    const ENTER_HANDLE_BEGIN: u64 = u64::MAX / 2 + 1;

    fn add_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
        monitor_id: Option<MonitorId>,
    ) {
        let handle = Self::ENTER_HANDLE_BEGIN + self.next_trigger_handle;
        self.next_trigger_handle += 1;
        if let Some(monitor_id) = monitor_id.clone() {
            self.capture
                .create_monitor(handle, monitor_id, pos, CaptureType::EnterOnly);
        } else {
            self.capture.create(handle, pos, CaptureType::EnterOnly);
        }
        self.incoming_conns.insert(addr);
        self.incoming_conn_info.insert(
            handle,
            Incoming {
                fingerprint,
                addr,
                pos,
                monitor_id,
            },
        );
    }

    fn update_incoming(
        &mut self,
        addr: SocketAddr,
        pos: Position,
        fingerprint: String,
        monitor_id: Option<MonitorId>,
    ) {
        let incoming = self
            .incoming_conn_info
            .iter_mut()
            .find(|(_, i)| i.addr == addr)
            .map(|(_, i)| i)
            .expect("no such client");
        let mut changed = false;
        if incoming.fingerprint != fingerprint {
            incoming.fingerprint = fingerprint.clone();
            changed = true;
        }
        if incoming.pos != pos {
            incoming.pos = pos;
            changed = true;
        }
        if incoming.monitor_id != monitor_id {
            incoming.monitor_id = monitor_id.clone();
            changed = true;
        }
        if changed {
            self.remove_incoming(addr);
            self.add_incoming(addr, pos, fingerprint.clone(), monitor_id);
            self.notify_frontend(FrontendEvent::IncomingDisconnected(addr));
            self.notify_frontend(FrontendEvent::DeviceEntered {
                fingerprint,
                addr,
                pos,
            });
        }
    }

    fn remove_incoming(&mut self, addr: SocketAddr) -> Option<SocketAddr> {
        let handle = self
            .incoming_conn_info
            .iter()
            .find(|(_, incoming)| incoming.addr == addr)
            .map(|(k, _)| *k)?;
        self.capture.destroy(handle);
        self.incoming_conns.remove(&addr);
        self.incoming_conn_info
            .remove(&handle)
            .map(|incoming| incoming.addr)
    }

    fn notify_frontend(&mut self, event: FrontendEvent) {
        self.pending_frontend_events.push_back(event);
        self.frontend_event_pending.notify_one();
    }

    fn add_authorized_key(&mut self, desc: String, fp: String) {
        self.authorized_keys.write().expect("lock").insert(fp, desc);
        self.refresh_grid_authorization();
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn remove_authorized_key(&mut self, fp: String) {
        self.authorized_keys.write().expect("lock").remove(&fp);
        self.refresh_grid_authorization();
        let keys = self.authorized_keys.read().expect("lock").clone();
        self.notify_frontend(FrontendEvent::AuthorizedUpdated(keys));
    }

    fn enumerate(&mut self) {
        let clients = self.client_manager.get_client_states();
        self.notify_frontend(FrontendEvent::Enumerate(clients));
    }

    fn add_client(&mut self) {
        let handle = self.client_manager.add_client();
        log::info!("added client {handle}");
        let (c, s) = self.client_manager.get_state(handle).unwrap();
        self.notify_frontend(FrontendEvent::Created(handle, c, s));
    }

    fn set_client_active(&mut self, handle: ClientHandle, active: bool) {
        if active {
            self.activate_client(handle);
        } else {
            self.deactivate_client(handle);
        }
    }

    fn deactivate_client(&mut self, handle: ClientHandle) {
        log::debug!("deactivating client {handle}");
        if self.client_manager.deactivate_client(handle) {
            self.capture.destroy(handle);
            self.broadcast_client(handle);
            log::info!("deactivated client {handle}");
        }
    }

    fn activate_client(&mut self, handle: ClientHandle) {
        log::debug!("activating client {handle}");

        /* resolve dns on activate */
        self.resolve(handle);

        /* deactivate potential other client at this position */
        let Some(pos) = self.client_manager.get_pos(handle) else {
            return;
        };

        if let Some(other) = self.client_manager.client_at(pos) {
            if other != handle {
                self.deactivate_client(other);
            }
        }

        /* activate the client */
        if self.client_manager.activate_client(handle) {
            /* notify capture and frontends */
            self.capture.create_points(
                handle,
                self.capture_points_for_client(handle),
                CaptureType::Default,
            );
            self.broadcast_client(handle);
            log::info!("activated client {handle} ({pos})");
        }
    }

    fn change_port(&mut self, port: u16) {
        if self.port != port {
            self.emulation.request_port_change(port);
        } else {
            self.notify_frontend(FrontendEvent::PortChanged(self.port, None));
        }
    }

    fn remove_client(&mut self, handle: ClientHandle) {
        self.audio.remove_peer(handle);
        self.incoming_audio_peers
            .retain(|_, connected_handle| *connected_handle != handle);
        if self
            .client_manager
            .remove_client(handle)
            .map(|(_, s)| s.active)
            .unwrap_or(false)
        {
            self.capture.destroy(handle);
        }
        self.notify_frontend(FrontendEvent::Deleted(handle));
    }

    fn update_fix_ips(&mut self, handle: ClientHandle, fix_ips: Vec<IpAddr>) {
        self.client_manager.set_fix_ips(handle, fix_ips);
        self.broadcast_client(handle);
    }

    fn update_hostname(&mut self, handle: ClientHandle, hostname: Option<String>) {
        log::info!("hostname changed: {hostname:?}");
        if self.client_manager.set_hostname(handle, hostname.clone()) {
            self.resolve(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_port(&mut self, handle: ClientHandle, port: u16) {
        self.client_manager.set_port(handle, port);
        self.broadcast_client(handle);
    }

    fn update_pos(&mut self, handle: ClientHandle, pos: Position) {
        // update state in event input emulator & input capture
        if self.client_manager.set_pos(handle, pos) {
            self.deactivate_client(handle);
            self.activate_client(handle);
        }
        self.broadcast_client(handle);
    }

    fn update_enter_hook(&mut self, handle: ClientHandle, enter_hook: Option<String>) {
        self.client_manager.set_enter_hook(handle, enter_hook);
        self.broadcast_client(handle);
    }

    fn update_leave_hook(&mut self, handle: ClientHandle, leave_hook: Option<String>) {
        self.client_manager.set_leave_hook(handle, leave_hook);
        self.broadcast_client(handle);
    }

    fn broadcast_client(&mut self, handle: ClientHandle) {
        let event = self
            .client_manager
            .get_state(handle)
            .map(|(c, s)| FrontendEvent::State(handle, c, s))
            .unwrap_or(FrontendEvent::NoSuchClient(handle));
        self.notify_frontend(event);
    }

    fn spawn_hook_command(&self, handle: ClientHandle, kind: HookKind) {
        let cmd = match kind {
            HookKind::Enter => self.client_manager.get_enter_cmd(handle),
            HookKind::Leave => self.client_manager.get_leave_cmd(handle),
        };
        let Some(cmd) = cmd else { return };
        tokio::task::spawn_local(async move {
            log::info!("spawning {kind} hook for client {handle}");
            let mut child = match Command::new("sh").arg("-c").arg(cmd.as_str()).spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::warn!("could not execute {kind} hook for client {handle}: {e}");
                    return;
                }
            };
            match child.wait().await {
                Ok(s) => {
                    if s.success() {
                        log::info!("{kind} hook for client {handle} ({cmd}) exited successfully");
                    } else {
                        log::warn!("{kind} hook for client {handle} ({cmd}) exited with {s}");
                    }
                }
                Err(e) => log::warn!("{kind} hook for client {handle} ({cmd}): {e}"),
            }
        });
    }
}

fn capture_position(position: Position) -> input_capture::Position {
    match position {
        Position::Left => input_capture::Position::Left,
        Position::Right => input_capture::Position::Right,
        Position::Top => input_capture::Position::Top,
        Position::Bottom => input_capture::Position::Bottom,
    }
}

fn can_route_monitor_grid(
    local_capture_supported: bool,
    local_emulation_supported: bool,
    peer_supported: bool,
    peer_authorized: bool,
) -> bool {
    local_capture_supported && local_emulation_supported && peer_supported && peer_authorized
}

fn is_authorized_grid_fingerprint(authorized: &HashMap<String, String>, fingerprint: &str) -> bool {
    authorized.contains_key(fingerprint)
}

fn is_monitor_grid_protocol(event: &lan_mouse_proto::ProtoEvent) -> bool {
    use lan_mouse_proto::ProtoEvent;
    matches!(
        event,
        ProtoEvent::MonitorGridCapabilities { .. }
            | ProtoEvent::MonitorCatalogRequest
            | ProtoEvent::MonitorCatalogChunk { .. }
            | ProtoEvent::MonitorCatalogAck { .. }
            | ProtoEvent::GridSnapshotChunk { .. }
            | ProtoEvent::GridSnapshotAck { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_grid_requires_local_support_and_an_authorized_grid_peer() {
        assert!(can_route_monitor_grid(true, true, true, true));
        assert!(!can_route_monitor_grid(false, true, true, true));
        assert!(!can_route_monitor_grid(true, false, true, true));
        assert!(!can_route_monitor_grid(true, true, false, true));
        assert!(!can_route_monitor_grid(true, true, true, false));
    }

    #[test]
    fn grid_sender_fingerprint_must_be_authorized() {
        let authorized = HashMap::from([("trusted".to_owned(), "known device".to_owned())]);
        assert!(is_authorized_grid_fingerprint(&authorized, "trusted"));
        assert!(!is_authorized_grid_fingerprint(&authorized, "untrusted"));
    }
}

#[derive(Clone, Copy, Debug)]
enum HookKind {
    Enter,
    Leave,
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookKind::Enter => f.write_str("enter"),
            HookKind::Leave => f.write_str("leave"),
        }
    }
}
