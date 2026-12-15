use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::{Duration, Instant},
};

use futures::StreamExt;
use input_capture::{
    CaptureError, CaptureEvent, CaptureHandle, CapturePoint, InputCapture, InputCaptureError,
};
use input_event::MonitorDescriptor;
use input_event::{Event, KeyboardEvent, scancode};
use lan_mouse_ipc::MonitorGrid;
use lan_mouse_proto::{AudioMessage, ClipboardUpdateId, ProtoEvent};
use local_channel::mpsc::{Receiver, Sender, channel};
use tokio::task::{JoinHandle, spawn_local};
use tokio_util::sync::CancellationToken;

use crate::clipboard::ClipboardPayload;
use crate::connect::{LanMouseConnection, NetworkEvent};
use crate::keyboard_layout;

pub(crate) struct Capture {
    cancellation_token: CancellationToken,
    request_tx: Sender<CaptureRequest>,
    task: JoinHandle<()>,
    event_rx: Receiver<ICaptureEvent>,
    audio_event_rx: tokio::sync::mpsc::Receiver<ICaptureEvent>,
}

#[derive(Clone)]
pub(crate) struct AudioSender(Sender<CaptureRequest>);

impl AudioSender {
    pub(crate) fn send(&self, handle: u64, message: AudioMessage) {
        self.0
            .send(CaptureRequest::Audio { handle, message })
            .expect("capture channel closed");
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use super::*;

    pub(crate) struct AudioChannel {
        sender: AudioSender,
        _receiver: Receiver<CaptureRequest>,
    }

    impl AudioChannel {
        pub(crate) fn sender(&self) -> &AudioSender {
            &self.sender
        }
    }

    pub(crate) fn audio_channel() -> AudioChannel {
        let (sender, receiver) = channel();
        AudioChannel {
            sender: AudioSender(sender),
            _receiver: receiver,
        }
    }
}

pub(crate) enum ICaptureEvent {
    /// a client was entered
    CaptureBegin(CaptureHandle),
    /// capture disabled
    CaptureDisabled,
    /// capture disabled
    CaptureEnabled,
    /// A (new) client was entered.
    /// In contrast to [`ICaptureEvent::CaptureBegin`] this
    /// event is only triggered when the capture was
    /// explicitly released in the meantime by
    /// either the remote client leaving its device region,
    /// a new device entering the screen or the release bind.
    ClientEntered(u64),
    /// The previously active client was left, i.e. capture
    /// was released for the given handle. Mirrors
    /// [`ICaptureEvent::ClientEntered`] for the leave side
    /// and fires on every release path (release-bind chord,
    /// remote `Leave`, explicit `Release` request, send
    /// failure, or destroy of the active capture).
    ClientLeft(u64),
    Clipboard {
        update_id: ClipboardUpdateId,
        payload: ClipboardPayload,
    },
    LocalMonitorCatalog {
        monitors: Vec<MonitorDescriptor>,
        supports_monitor_grid: bool,
    },
    PeerConnected(CaptureHandle),
    PeerStatus(CaptureHandle, bool),
    PeerProtocol {
        handle: CaptureHandle,
        event: ProtoEvent,
    },
    Audio {
        handle: u64,
        message: AudioMessage,
    },
    PeerDisconnected {
        handle: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CaptureType {
    /// a normal input capture
    Default,
    /// A capture only interested in [`CaptureEvent::Begin`] events.
    /// The capture is released immediately, if there is no
    /// Default capture at the same position.
    EnterOnly,
}

#[derive(Clone, Debug)]
enum CaptureRequest {
    /// capture must release the mouse
    Release,
    /// activate the selected peer as if its edge had been crossed
    JumpTo(CaptureHandle),
    /// add a capture client
    Create(CaptureHandle, Vec<CapturePoint>, CaptureType),
    /// destory a capture client
    Destroy(CaptureHandle),
    /// reenable input capture
    Reenable,
    /// set release bind
    SetReleaseBind(Vec<scancode::Linux>),
    Clipboard {
        update_id: ClipboardUpdateId,
        payload: ClipboardPayload,
    },
    CancelClipboardTransfers,
    DiscoverMonitors(CaptureHandle),
    SendProto(CaptureHandle, ProtoEvent),
    SetMonitorGrid(Option<MonitorGrid>, String),
    Audio {
        handle: u64,
        message: AudioMessage,
    },
}

impl Capture {
    pub(crate) fn new(
        backend: Option<input_capture::Backend>,
        conn: LanMouseConnection,
        release_bind: Vec<scancode::Linux>,
    ) -> Self {
        let (request_tx, request_rx) = channel();
        let (event_tx, event_rx) = channel();
        let (audio_event_tx, audio_event_rx) = tokio::sync::mpsc::channel(4);
        let cancellation_token = CancellationToken::new();
        let capture_task = CaptureTask {
            active_client: None,
            backend,
            cancellation_token: cancellation_token.clone(),
            captures: Default::default(),
            conn,
            event_tx,
            request_rx,
            audio_event_tx,
            release_bind: Rc::new(RefCell::new(release_bind)),
            state: Default::default(),
            monitor_grid: None,
            local_fingerprint: String::new(),
            last_keyboard_layout: None,
            keyboard_layout_synced: false,
        };
        let task = spawn_local(capture_task.run());
        Self {
            cancellation_token,
            request_tx,
            task,
            event_rx,
            audio_event_rx,
        }
    }

    pub(crate) fn reenable(&self) {
        self.request_tx
            .send(CaptureRequest::Reenable)
            .expect("channel closed");
    }

    pub(crate) async fn terminate(&mut self) {
        self.cancellation_token.cancel();
        log::debug!("terminating capture");
        if let Err(e) = (&mut self.task).await {
            log::warn!("{e}");
        }
    }

    pub(crate) fn create(
        &self,
        handle: CaptureHandle,
        pos: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let point = CapturePoint::directional(to_capture_pos(pos));
        self.request_tx
            .send(CaptureRequest::Create(handle, vec![point], capture_type))
            .expect("channel closed");
    }

    pub(crate) fn create_points(
        &self,
        handle: CaptureHandle,
        points: Vec<CapturePoint>,
        capture_type: CaptureType,
    ) {
        self.request_tx
            .send(CaptureRequest::Create(handle, points, capture_type))
            .expect("channel closed");
    }

    pub(crate) fn replace_points(
        &self,
        handle: CaptureHandle,
        points: Vec<CapturePoint>,
        capture_type: CaptureType,
    ) {
        self.destroy(handle);
        self.create_points(handle, points, capture_type);
    }

    pub(crate) fn create_monitor(
        &self,
        handle: CaptureHandle,
        monitor_id: input_event::MonitorId,
        edge: lan_mouse_ipc::Position,
        capture_type: CaptureType,
    ) {
        let edge = to_capture_pos(edge);
        self.create_points(
            handle,
            vec![CapturePoint {
                monitor_id: Some(monitor_id),
                edge,
            }],
            capture_type,
        );
    }

    pub(crate) fn discover_monitors(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::DiscoverMonitors(handle))
            .expect("channel closed");
    }

    pub(crate) fn send_proto(&self, handle: CaptureHandle, event: ProtoEvent) {
        self.request_tx
            .send(CaptureRequest::SendProto(handle, event))
            .expect("channel closed");
    }

    pub(crate) fn set_monitor_grid(&self, grid: Option<MonitorGrid>, local_fingerprint: String) {
        self.request_tx
            .send(CaptureRequest::SetMonitorGrid(grid, local_fingerprint))
            .expect("channel closed");
    }

    pub(crate) fn destroy(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::Destroy(handle))
            .expect("channel closed");
    }

    pub(crate) fn release(&self) {
        self.request_tx
            .send(CaptureRequest::Release)
            .expect("channel closed");
    }

    pub(crate) fn jump_to(&self, handle: CaptureHandle) {
        self.request_tx
            .send(CaptureRequest::JumpTo(handle))
            .expect("channel closed");
    }

    pub(crate) async fn event(&mut self) -> ICaptureEvent {
        tokio::select! {
            event = self.event_rx.recv() => event.expect("channel closed"),
            event = self.audio_event_rx.recv() => event.expect("audio event channel closed"),
        }
    }

    pub(crate) fn set_release_bind(&mut self, bind: Vec<scancode::Linux>) {
        let _ = self.request_tx.send(CaptureRequest::SetReleaseBind(bind));
    }

    pub(crate) fn broadcast_clipboard(
        &self,
        update_id: ClipboardUpdateId,
        payload: ClipboardPayload,
    ) {
        self.request_tx
            .send(CaptureRequest::Clipboard { update_id, payload })
            .expect("channel closed");
    }

    pub(crate) fn cancel_clipboard_transfers(&self) {
        self.request_tx
            .send(CaptureRequest::CancelClipboardTransfers)
            .expect("channel closed");
    }

    pub(crate) fn audio_sender(&self) -> AudioSender {
        AudioSender(self.request_tx.clone())
    }
}

fn is_monitor_grid_protocol_event(event: &ProtoEvent) -> bool {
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

/// debounce a statement `$st`, i.e. the statement is executed only if the
/// time since the previous execution is at least `$dur`.
/// `$prev` is used to keep track of this timestamp
macro_rules! debounce {
    ($prev:ident, $dur:expr, $st:stmt) => {
        let exec = match $prev.get() {
            None => true,
            Some(instant) if instant.elapsed() > $dur => true,
            _ => false,
        };
        if exec {
            $prev.replace(Some(Instant::now()));
            $st
        }
    };
}

struct CaptureTask {
    active_client: Option<CaptureHandle>,
    backend: Option<input_capture::Backend>,
    cancellation_token: CancellationToken,
    captures: Vec<(CaptureHandle, Vec<CapturePoint>, CaptureType)>,
    conn: LanMouseConnection,
    event_tx: Sender<ICaptureEvent>,
    release_bind: Rc<RefCell<Vec<scancode::Linux>>>,
    request_rx: Receiver<CaptureRequest>,
    audio_event_tx: tokio::sync::mpsc::Sender<ICaptureEvent>,
    state: State,
    monitor_grid: Option<MonitorGrid>,
    local_fingerprint: String,
    last_keyboard_layout: Option<lan_mouse_proto::KeyboardLayout>,
    keyboard_layout_synced: bool,
}

impl CaptureTask {
    fn add_capture(
        &mut self,
        handle: CaptureHandle,
        points: Vec<CapturePoint>,
        capture_type: CaptureType,
    ) {
        self.captures.push((handle, points, capture_type));
    }

    fn remove_capture(&mut self, handle: CaptureHandle) {
        self.captures.retain(|&(h, ..)| handle != h);
    }

    fn is_default_capture_at(&self, point: &CapturePoint) -> bool {
        self.captures
            .iter()
            .any(|(_, points, t)| points.contains(point) && *t == CaptureType::Default)
    }

    fn get_type(&self, handle: CaptureHandle) -> Option<CaptureType> {
        self.captures
            .iter()
            .find(|(h, ..)| *h == handle)
            .map(|(_, _, capture_type)| *capture_type)
    }

    async fn run(mut self) {
        loop {
            if let Err(e) = self.do_capture().await {
                log::warn!("input capture exited: {e}");
            }
            loop {
                tokio::select! {
                    r = self.request_rx.recv() => match r.expect("channel closed") {
                        CaptureRequest::Reenable => break,
                        CaptureRequest::Create(h, p, t) => self.add_capture(h, p, t),
                        CaptureRequest::Destroy(h) => self.remove_capture(h),
                        CaptureRequest::Release => { /* nothing to do */ }
                        CaptureRequest::JumpTo(_) => {
                            log::debug!("ignoring screen shortcut while input capture is unavailable");
                        }
                        CaptureRequest::SetReleaseBind(bind) => {
                            self.release_bind.borrow_mut().clone_from(&bind);
                        }
                        CaptureRequest::Clipboard { update_id, payload } => {
                            self.conn.broadcast_clipboard(update_id, payload).await;
                        }
                        CaptureRequest::CancelClipboardTransfers => {
                            self.conn.cancel_clipboard_transfers().await;
                        }
                        CaptureRequest::DiscoverMonitors(handle) => {
                            if let Err(error) = self.conn.send(ProtoEvent::MonitorCatalogRequest, handle).await {
                                log::debug!("monitor discovery request for {handle} is queued by connection setup: {error}");
                            }
                        }
                        CaptureRequest::SendProto(handle, event) => {
                            if let Err(error) = self.conn.send(event, handle).await {
                                log::debug!("monitor protocol send to {handle} failed: {error}");
                            }
                        }
                        CaptureRequest::SetMonitorGrid(grid, fingerprint) => {
                            self.monitor_grid = grid;
                            self.local_fingerprint = fingerprint;
                        }
                        CaptureRequest::Audio { handle, message } => {
                            if let Err(error) = self.conn.send_audio(message, handle).await {
                                log::debug!("audio send to client {handle} deferred: {error}");
                            }
                        }
                    },
                    (handle, event) = self.conn.recv() => {
                        match event {
                            NetworkEvent::Clipboard { update_id, payload } => {
                                self.event_tx.send(ICaptureEvent::Clipboard { update_id, payload }).expect("channel closed");
                            }
                            NetworkEvent::Connected => {
                                self.event_tx.send(ICaptureEvent::PeerConnected(handle)).expect("channel closed");
                            }
                            NetworkEvent::Disconnected => {
                                self.event_tx.send(ICaptureEvent::PeerDisconnected { handle }).expect("channel closed");
                            }
                            NetworkEvent::PeerStatus { changed } => {
                                self.event_tx.send(ICaptureEvent::PeerStatus(handle, changed)).expect("channel closed");
                            }
                            NetworkEvent::Proto(event) => {
                                if is_monitor_grid_protocol_event(&event) {
                                    self.event_tx.send(ICaptureEvent::PeerProtocol { handle, event }).expect("channel closed");
                                } else {
                                    log::trace!("ignoring input network event from {handle} while input capture is unavailable");
                                }
                            }
                            NetworkEvent::Audio(message) => {
                                if let Err(error) = self.audio_event_tx.try_send(ICaptureEvent::Audio { handle, message }) {
                                    log::debug!("dropping audio event from client {handle}: {error}");
                                }
                            }
                        }
                    },
                    _ = self.cancellation_token.cancelled() => return,
                }
            }
        }
    }

    async fn do_capture(&mut self) -> Result<(), InputCaptureError> {
        /* allow cancelling capture request */
        let mut capture = tokio::select! {
            r = InputCapture::new(self.backend) => r?,
            _ = self.cancellation_token.cancelled() => return Ok(()),
        };

        self.event_tx
            .send(ICaptureEvent::LocalMonitorCatalog {
                monitors: capture.monitor_catalog(),
                supports_monitor_grid: capture.supports_monitor_grid(),
            })
            .expect("channel closed");

        let _capture_guard = DropGuard::new(
            self.event_tx.clone(),
            ICaptureEvent::CaptureEnabled,
            ICaptureEvent::CaptureDisabled,
        );

        /* create barriers for active clients */
        let r = self.create_captures(&mut capture).await;
        if let Err(e) = r {
            capture.terminate().await?;
            return Err(e.into());
        }

        let r = self.do_capture_session(&mut capture).await;

        // FIXME replace with async drop when stabilized
        capture.terminate().await?;

        r
    }

    async fn create_captures(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        let captures = self.captures.clone();
        for (handle, points, _type) in captures {
            tokio::select! {
                r = capture.create(handle, points) => r?,
                _ = self.cancellation_token.cancelled() => return Ok(()),
            }
        }
        Ok(())
    }

    async fn do_capture_session(
        &mut self,
        capture: &mut InputCapture,
    ) -> Result<(), InputCaptureError> {
        let mut last_monitor_catalog = capture.monitor_catalog();
        let mut monitor_catalog_refresh = tokio::time::interval(std::time::Duration::from_secs(2));
        monitor_catalog_refresh.tick().await;
        loop {
            tokio::select! {
                _ = monitor_catalog_refresh.tick() => {
                    let catalog = capture.monitor_catalog();
                    if catalog != last_monitor_catalog {
                        last_monitor_catalog = catalog.clone();
                        self.event_tx.send(ICaptureEvent::LocalMonitorCatalog {
                            monitors: catalog,
                            supports_monitor_grid: capture.supports_monitor_grid(),
                        }).expect("channel closed");
                    }
                },
                event = capture.next() => match event {
                    Some(event) => self.handle_capture_event(capture, event?).await?,
                    None => return Ok(()),
                },
                (handle, event) = self.conn.recv() => {
                    let event = match event {
                        NetworkEvent::Clipboard { update_id, payload } => {
                            self.event_tx.send(ICaptureEvent::Clipboard { update_id, payload }).expect("channel closed");
                            continue;
                        }
                        NetworkEvent::Connected => {
                            self.event_tx.send(ICaptureEvent::PeerConnected(handle)).expect("channel closed");
                            continue;
                        }
                        NetworkEvent::Disconnected => {
                            self.event_tx.send(ICaptureEvent::PeerDisconnected { handle }).expect("channel closed");
                            if self.active_client == Some(handle) {
                                self.release_capture(capture).await?;
                            }
                            continue;
                        }
                        NetworkEvent::PeerStatus { changed } => {
                            self.event_tx.send(ICaptureEvent::PeerStatus(handle, changed)).expect("channel closed");
                            continue;
                        }
                        NetworkEvent::Proto(event)
                            if is_monitor_grid_protocol_event(&event) =>
                        {
                            self.event_tx.send(ICaptureEvent::PeerProtocol { handle, event }).expect("channel closed");
                            continue;
                        }
                        NetworkEvent::Audio(message) => {
                            if let Err(error) = self.audio_event_tx.try_send(ICaptureEvent::Audio { handle, message }) {
                                log::debug!("dropping audio event from client {handle}: {error}");
                            }
                            continue;
                        }
                        NetworkEvent::Proto(event) => event,
                    };
                    if let Some(active) = self.active_client {
                        if handle != active {
                            // we only care about events coming from the client we are currently connected to
                            // only `Ack` and `Leave` are relevant
                            continue
                        }
                    }

                    match event {
                        // connection acknowlegded => set state to Sending
                        ProtoEvent::Ack(_) => {
                            log::info!("client {handle} acknowledged the connection!");
                            self.state = State::Sending;
                        }
                        // client disconnected
                        ProtoEvent::Leave(_) => {
                            log::info!("releasing capture: left remote client device region");
                            self.release_capture(capture).await?;
                        },
                        event => self.event_tx.send(ICaptureEvent::PeerProtocol { handle, event }).expect("channel closed"),
                    }
                },
                e = self.request_rx.recv() => match e.expect("channel closed") {
                    CaptureRequest::Reenable => { /* already active */ },
                    CaptureRequest::Release => self.release_capture(capture).await?,
                    CaptureRequest::JumpTo(handle) => {
                        if self.active_client == Some(handle) {
                            continue;
                        }
                        let point = self
                            .captures
                            .iter()
                            .find(|(capture_handle, _, capture_type)| {
                                *capture_handle == handle && *capture_type == CaptureType::Default
                            })
                            .and_then(|(_, points, _)| points.first())
                            .cloned();
                        let Some(point) = point else {
                            log::debug!("no screen edge registered for shortcut target {handle}");
                            continue;
                        };
                        self.release_capture(capture).await?;
                        if let Err(error) = capture.jump_to(&point).await {
                            log::warn!("could not switch to device {handle} from shortcut: {error}");
                        }
                    }
                    CaptureRequest::Create(h, p, t) => {
                        self.add_capture(h, p.clone(), t);
                        capture.create(h, p).await?;
                    }
                    CaptureRequest::Destroy(h) => {
                        // If the capture we're tearing down is the
                        // currently-active one, treat this as a
                        // release for hook purposes. The release_capture
                        // path also clears active_client and flushes
                        // pressed-key state to the peer; without this,
                        // `cli deactivate` (or a hostname change
                        // re-creating the client) would skip leave_hook.
                        if self.active_client == Some(h) {
                            self.release_capture(capture).await?;
                        }
                        self.remove_capture(h);
                        capture.destroy(h).await?;
                    }
                    CaptureRequest::SetReleaseBind(bind) => {
                        self.release_bind.borrow_mut().clone_from(&bind);
                    }
                    CaptureRequest::DiscoverMonitors(handle) => {
                        if let Err(error) = self.conn.send(ProtoEvent::MonitorCatalogRequest, handle).await {
                            log::debug!("monitor discovery request for {handle} is queued by connection setup: {error}");
                        }
                    }
                    CaptureRequest::SendProto(handle, event) => {
                        if let Err(error) = self.conn.send(event, handle).await {
                            log::debug!("monitor protocol send to {handle} failed: {error}");
                        }
                    }
                    CaptureRequest::SetMonitorGrid(grid, fingerprint) => {
                        self.monitor_grid = grid;
                        self.local_fingerprint = fingerprint;
                    }
                    CaptureRequest::Clipboard { update_id, payload } => {
                        self.conn.broadcast_clipboard(update_id, payload).await;
                    }
                    CaptureRequest::CancelClipboardTransfers => {
                        self.conn.cancel_clipboard_transfers().await;
                    }
                    CaptureRequest::Audio { handle, message } => {
                        if let Err(error) = self.conn.send_audio(message, handle).await {
                            log::debug!("audio send to client {handle} deferred: {error}");
                        }
                    }
                },
                _ = self.cancellation_token.cancelled() => break,
            }
        }
        Ok(())
    }

    async fn handle_capture_event(
        &mut self,
        capture: &mut InputCapture,
        event: (CaptureHandle, CapturePoint, CaptureEvent),
    ) -> Result<(), CaptureError> {
        let (handle, point, event) = event;
        log::trace!("({handle}): {event:?}");

        if capture.keys_pressed(&self.release_bind.borrow()) {
            log::info!("releasing capture: release-bind pressed");
            return self.release_capture(capture).await;
        }

        let Some(capture_type) = self.get_type(handle) else {
            log::debug!("ignoring event for removed capture {handle}");
            if self.active_client == Some(handle) {
                self.release_capture(capture).await?;
            }
            return Ok(());
        };

        if event == CaptureEvent::Begin {
            self.event_tx
                .send(ICaptureEvent::CaptureBegin(handle))
                .expect("channel closed");
        }

        // enter only capture (for incoming connections)
        if capture_type == CaptureType::EnterOnly {
            // if there is no active outgoing connection at the current capture,
            // we release the capture
            if !self.is_default_capture_at(&point) {
                log::info!("releasing capture: no active client at this position");
                capture.release().await?;
            }
            // we dont care about events from incoming handles except for releasing the capture
            return Ok(());
        }

        let is_begin = event == CaptureEvent::Begin;
        let monitor_enter = if let Some(source_monitor) = point.monitor_id.as_ref() {
            self.monitor_grid.as_ref().and_then(|grid| {
                let target = crate::monitor_grid::route(
                    grid,
                    &self.local_fingerprint,
                    source_monitor,
                    to_ipc_pos(point.edge),
                )?;
                if self.conn.peer_fingerprint(handle).as_deref()
                    != Some(target.owner_fingerprint.as_str())
                    || !self.conn.supports_monitor_grid(handle)
                {
                    return None;
                }
                Some(ProtoEvent::EnterMonitor {
                    monitor_id: target.monitor_id,
                    edge: to_proto_pos(point.edge.opposite()),
                })
            })
        } else {
            None
        };
        if is_begin && point.monitor_id.is_some() && monitor_enter.is_none() {
            log::info!("releasing capture: monitor grid destination is unavailable");
            return capture.release().await;
        }

        // activated a new client
        if is_begin && Some(handle) != self.active_client {
            self.state = State::WaitingForAck;
            self.active_client.replace(handle);
            self.last_keyboard_layout = None;
            self.keyboard_layout_synced = false;
            self.event_tx
                .send(ICaptureEvent::ClientEntered(handle))
                .expect("channel closed");
        }

        let opposite_pos = to_proto_pos(point.edge.opposite());

        // The layout event must precede Enter and the first key. While waiting
        // for Enter's acknowledgment, repeat it because an initial send can
        // trigger the background DTLS connection and be dropped as a result.
        let keyboard_activity =
            is_begin || matches!(&event, CaptureEvent::Input(Event::Keyboard(_)));
        let keyboard_layout = if keyboard_activity {
            let configured_layout = self.conn.keyboard_layout(handle);
            keyboard_layout::effective_layout(configured_layout.as_deref())
        } else {
            self.last_keyboard_layout
        };
        if is_begin
            || self.state == State::WaitingForAck
            || !self.keyboard_layout_synced
            || (keyboard_activity && self.last_keyboard_layout != keyboard_layout)
        {
            if let Err(e) = self
                .conn
                .send(ProtoEvent::KeyboardLayout(keyboard_layout), handle)
                .await
            {
                const DUR: Duration = Duration::from_millis(500);
                debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
                self.release_capture(capture).await?;
                return Ok(());
            }
            self.last_keyboard_layout = keyboard_layout;
            self.keyboard_layout_synced = true;
        }

        let event = match event {
            CaptureEvent::Begin => monitor_enter
                .clone()
                .unwrap_or(ProtoEvent::Enter(opposite_pos)),
            CaptureEvent::Input(e) => match self.state {
                // connection not acknowledged, repeat `Enter` event
                State::WaitingForAck => monitor_enter.unwrap_or(ProtoEvent::Enter(opposite_pos)),
                State::Sending => ProtoEvent::Input(e),
            },
        };

        if let Err(e) = self.conn.send(event, handle).await {
            const DUR: Duration = Duration::from_millis(500);
            debounce!(PREV_LOG, DUR, log::warn!("releasing capture: {e}"));
            // Funnel through release_capture so the leave_hook
            // fires and active_client is cleared (without this the
            // active_client field would stay stale until the next
            // Begin from a different handle).
            self.release_capture(capture).await?;
        }
        Ok(())
    }

    async fn release_capture(&mut self, capture: &mut InputCapture) -> Result<(), CaptureError> {
        // If we have an active client, notify them we're leaving
        if let Some(handle) = self.active_client.take() {
            self.last_keyboard_layout = None;
            self.keyboard_layout_synced = false;
            // Surface the leave to the service layer so it can fire
            // the per-client leave_hook. Sent before the network
            // teardown below so we never race against the peer
            // disappearing.
            self.event_tx
                .send(ICaptureEvent::ClientLeft(handle))
                .expect("channel closed");
            // Synthesize key-up events for every key still held in the
            // capture's pressed_keys set BEFORE sending Leave. Without
            // this, pressing the release-bind chord (typically all four
            // modifiers) leaves the peer with phantom held modifiers:
            // the down events were forwarded while capture was active,
            // but the matching up events arrive after the local tap
            // flips to passthrough and never reach the peer. The peer
            // then runs every subsequent keystroke through those held
            // mods until its watchdog times out (1+ s) or our Leave
            // arrives — and Leave can be lost over UDP/DTLS.
            for key in capture.take_pressed_keys() {
                let key_up = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Key {
                    time: 0,
                    key: key as u32,
                    state: 0,
                }));
                if let Err(e) = self.conn.send(key_up, handle).await {
                    log::warn!("failed to send key-up to client {handle}: {e}");
                }
            }
            // Reset the modifier mask too. The peer's input-emulation
            // layer keeps a separate XKB-style modifier state that's
            // updated by KeyboardEvent::Modifiers, distinct from the
            // pressed_keys set drained above. Without this, an
            // already-locked CapsLock would survive the release.
            let mods_zero = ProtoEvent::Input(Event::Keyboard(KeyboardEvent::Modifiers {
                depressed: 0,
                latched: 0,
                locked: 0,
                group: 0,
            }));
            if let Err(e) = self.conn.send(mods_zero, handle).await {
                log::warn!("failed to reset modifiers on client {handle}: {e}");
            }

            log::info!("sending Leave event to client {handle}");
            if let Err(e) = self.conn.send(ProtoEvent::Leave(0), handle).await {
                log::warn!("failed to send Leave to client {handle}: {e}");
            }
        }
        capture.release().await
    }
}

thread_local! {
    static PREV_LOG: Cell<Option<Instant>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    WaitingForAck,
    Sending,
}

fn to_capture_pos(pos: lan_mouse_ipc::Position) -> input_capture::Position {
    match pos {
        lan_mouse_ipc::Position::Left => input_capture::Position::Left,
        lan_mouse_ipc::Position::Right => input_capture::Position::Right,
        lan_mouse_ipc::Position::Top => input_capture::Position::Top,
        lan_mouse_ipc::Position::Bottom => input_capture::Position::Bottom,
    }
}

fn to_ipc_pos(pos: input_capture::Position) -> lan_mouse_ipc::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_ipc::Position::Left,
        input_capture::Position::Right => lan_mouse_ipc::Position::Right,
        input_capture::Position::Top => lan_mouse_ipc::Position::Top,
        input_capture::Position::Bottom => lan_mouse_ipc::Position::Bottom,
    }
}

fn to_proto_pos(pos: input_capture::Position) -> lan_mouse_proto::Position {
    match pos {
        input_capture::Position::Left => lan_mouse_proto::Position::Left,
        input_capture::Position::Right => lan_mouse_proto::Position::Right,
        input_capture::Position::Top => lan_mouse_proto::Position::Top,
        input_capture::Position::Bottom => lan_mouse_proto::Position::Bottom,
    }
}

struct DropGuard<T> {
    tx: Sender<T>,
    on_drop: Option<T>,
}

impl<T> DropGuard<T> {
    fn new(tx: Sender<T>, on_new: T, on_drop: T) -> Self {
        tx.send(on_new).expect("channel closed");
        let on_drop = Some(on_drop);
        Self { tx, on_drop }
    }
}

impl<T> Drop for DropGuard<T> {
    fn drop(&mut self) {
        self.tx
            .send(self.on_drop.take().expect("item"))
            .expect("channel closed");
    }
}
