// SPDX-License-Identifier: GPL-3.0-only

//! The system daemon: owns the virtio-serial port, serves the host's D-Bus
//! session on it, injects the pointer, and hands the rest to the session
//! agent of the user in front of the screen.

mod agents;
mod consent;
mod host;
mod logind;
mod mouse;
pub(crate) mod printcaps;
mod printers;
mod xps;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use proto::AGENT_PATH;
use tokio::sync::mpsc;
use zbus::Connection;
use zbus::connection::AuthMechanism;

use crate::channel::port::{Port, PortEvent};
use crate::channel::transport;
use agents::Agent;
use host::{
    AgentIface, CameraIface, ClipboardIface, ConsentIface, DisplayIface, DriveIface,
    FileClipboardIface, FileTransferIface, MouseIface, PrinterIface,
};
use mouse::MouseHandle;

/// Longest wait for one call to the host or to a session agent.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(55);
/// Longest wait for a session agent to drop the host session's state.
const RESET_TIMEOUT: Duration = Duration::from_secs(5);

const STATE_DIR: &str = "/var/lib/ameleo-display-agent";

/// Desktop effects the host turned off, `true` meaning disabled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Effects {
    pub no_wallpaper: bool,
    pub no_font_smoothing: bool,
    pub no_animation: bool,
}

impl Effects {
    fn path() -> std::path::PathBuf {
        std::path::Path::new(STATE_DIR).join("effects")
    }

    /// Kept across reboots, applied again at every logon.
    fn load() -> Self {
        let text = std::fs::read_to_string(Self::path()).unwrap_or_default();
        let on = |key: &str| text.lines().any(|l| l.trim() == key);
        Self {
            no_wallpaper: on("no-wallpaper"),
            no_font_smoothing: on("no-font-smoothing"),
            no_animation: on("no-animation"),
        }
    }

    fn save(self) {
        let mut text = String::new();
        for (on, key) in [
            (self.no_wallpaper, "no-wallpaper"),
            (self.no_font_smoothing, "no-font-smoothing"),
            (self.no_animation, "no-animation"),
        ] {
            if on {
                text.push_str(key);
                text.push('\n');
            }
        }
        let res =
            std::fs::create_dir_all(STATE_DIR).and_then(|()| std::fs::write(Self::path(), text));
        if let Err(e) = res {
            tracing::warn!("cannot save the desktop effects: {e}");
        }
    }
}

/// A client camera, kept to be given to the next active agent.
pub struct CameraInfo {
    pub name: String,
    pub formats: Vec<(u32, u32, u32, u32)>,
    /// An app of the active session uses it.
    pub streaming: bool,
    /// Its controls, with their current values.
    pub controls: Vec<proto::camera_control::Control>,
}

/// A client drive, kept to be mounted in the next active session.
pub struct DriveInfo {
    pub name: String,
    pub label: String,
}

/// What a camera tells the host.
pub enum CameraSignal {
    /// `StreamRequested(format)`, or `StreamStopped`.
    Stream(Option<u32>),
    KeyFrame,
    /// `ControlRequested(set, property, mode, value)`.
    Control(u8, u8, u8, i32),
}

/// Clipboard requests to the active session agent, in the host's order.
enum ClipCmd {
    Grab {
        serial: u32,
        mimes: Vec<String>,
    },
    Release,
    /// The active agent changed.
    Activated {
        old: Option<Arc<Agent>>,
        new: Option<Arc<Agent>>,
    },
}

/// A host file transfer, forwarded to one session agent.
struct Transfer {
    agent: Arc<Agent>,
    id: u32,
}

pub struct Shared {
    pub mouse: MouseHandle,
    /// The active session is locked, or no user session is active.
    pub locked: AtomicBool,
    pub max_clipboard: AtomicI32,
    /// The seat0 session in front of the screen.
    active: Mutex<logind::Active>,
    logind: Option<Arc<logind::Logind>>,
    /// Connected session agents, oldest first.
    agents: Mutex<Vec<Arc<Agent>>>,
    /// The agent that gets the host's requests.
    current: Mutex<Option<Arc<Agent>>>,
    /// The host D-Bus session, once established.
    host: Mutex<Option<Connection>>,
    /// The host's clipboard grab, given again to a new active agent.
    host_grab: Mutex<Option<(u32, Vec<String>)>>,
    /// The last guest clipboard signal sent to the host was `Released`:
    /// another one would say nothing new. Cleared when the host session or
    /// the active agent changes, so that a real change is always sent.
    guest_released: AtomicBool,
    /// The client cameras, by id.
    cameras: Mutex<std::collections::BTreeMap<u32, CameraInfo>>,
    /// The client printers.
    printers: Arc<printers::Printers>,
    /// The client drives, by id.
    drives: Mutex<std::collections::BTreeMap<u32, DriveInfo>>,
    effects: Mutex<Effects>,
    transfers: Mutex<HashMap<u32, Transfer>>,
    next_transfer: AtomicU32,
    clip: mpsc::UnboundedSender<ClipCmd>,
    /// The user's consents to remote viewing or control.
    consents: consent::Consents,
}

impl Shared {
    fn new(
        mouse: MouseHandle,
        logind: Option<Arc<logind::Logind>>,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ClipCmd>) {
        let (clip, clip_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Self {
            mouse,
            locked: AtomicBool::new(true),
            max_clipboard: AtomicI32::new(-1),
            active: Mutex::new(logind::Active {
                locked: true,
                ..Default::default()
            }),
            logind,
            agents: Mutex::new(Vec::new()),
            current: Mutex::new(None),
            host: Mutex::new(None),
            host_grab: Mutex::new(None),
            guest_released: AtomicBool::new(false),
            cameras: Mutex::new(Default::default()),
            drives: Mutex::new(Default::default()),
            printers: Arc::default(),
            effects: Mutex::new(Effects::load()),
            transfers: Mutex::new(HashMap::new()),
            next_transfer: AtomicU32::new(0),
            clip,
            consents: consent::Consents::new(),
        });
        (shared, clip_rx)
    }

    pub fn host(&self) -> Option<Connection> {
        self.host.lock().unwrap().clone()
    }

    pub fn current(&self) -> Option<Arc<Agent>> {
        self.current.lock().unwrap().clone()
    }

    /// The user in front of the screen.
    pub fn active_uid(&self) -> Option<u32> {
        self.active.lock().unwrap().uid
    }

    /// Makes `queue` the default printer of the active user.
    pub fn set_default_printer(&self, queue: &str) {
        let Some(agent) = self.current() else { return };
        let queue = queue.to_string();
        tokio::spawn(async move {
            if let Err(e) = agent.session().await.set_default_printer(&queue).await {
                tracing::warn!(agent = agent.id, "default printer not set: {e}");
            }
        });
    }

    /// Per host session state goes away with the D-Bus session or the
    /// client.
    /// Drops the host session's state at once; the session agents drop
    /// theirs in the background (see [`Self::reset_agents`]).
    pub fn reset(self: &Arc<Self>) {
        consent::stop_all(self, false);
        self.clear();
        let this = self.clone();
        tokio::spawn(async move { this.reset_agents().await });
    }

    fn clear(&self) {
        *self.host_grab.lock().unwrap() = None;
        self.transfers.lock().unwrap().clear();
        // The agents remove theirs with the reset.
        self.cameras.lock().unwrap().clear();
        self.drives.lock().unwrap().clear();
        self.printers.orphan_all();
        self.max_clipboard.store(-1, Ordering::Relaxed);
        self.mouse.send(mouse::Cmd::ReleaseAll);
    }

    /// Tells every session agent to drop the host session's state, and
    /// waits until they did (or did not answer within a few seconds).
    async fn reset_agents(&self) {
        let agents: Vec<Arc<Agent>> = self.agents.lock().unwrap().clone();
        for agent in agents {
            let res =
                tokio::time::timeout(RESET_TIMEOUT, async { agent.session().await.reset().await })
                    .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::debug!(agent = agent.id, "reset not delivered: {e}"),
                Err(_) => {
                    tracing::warn!(agent = agent.id, "the session agent did not reset in time")
                }
            }
        }
    }

    /// `Agent1.Reset`: the client went away. Everything is dropped before
    /// the call returns, so no later host call meets the old state, and the
    /// user's session is locked.
    pub async fn reset_client(&self) {
        consent::stop_all(self, true);
        self.clear();
        self.reset_agents().await;
        // Locked again even if it seems locked: a stale state must not
        // leave the session open behind the client that went away.
        let active = self.active.lock().unwrap().clone();
        if active.id.is_empty() || !active.user {
            return;
        }
        if let Some(logind) = self.logind.clone() {
            match logind.lock(&active.id).await {
                Ok(()) => tracing::info!(session = active.id, "session locked"),
                Err(e) => tracing::warn!("cannot lock session {}: {e}", active.id),
            }
        }
    }

    /// Picks the agent of the active user (the newest one) and tells
    /// whoever needs to know when it changed.
    fn refresh_current(&self) {
        let uid = self.active.lock().unwrap().uid;
        let new = self
            .agents
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|a| Some(a.uid) == uid)
            .cloned();
        let old = {
            let mut current = self.current.lock().unwrap();
            if current.as_ref().map(|a| a.id) == new.as_ref().map(|a| a.id) {
                return;
            }
            std::mem::replace(&mut *current, new.clone())
        };
        // The consents belong to the user who gave them.
        consent::stop_all(self, true);
        tracing::info!(
            old = old.as_ref().map(|a| a.id),
            new = new.as_ref().map(|a| a.id),
            "active session agent"
        );
        self.mouse.send(mouse::Cmd::Layout(
            new.as_ref()
                .map(|a| a.layout.lock().unwrap().clone())
                .unwrap_or_default(),
        ));
        self.guest_released.store(false, Ordering::Relaxed);
        let _ = self.clip.send(ClipCmd::Activated { old, new });
    }

    fn set_effects(&self, effects: Effects) {
        *self.effects.lock().unwrap() = effects;
        effects.save();
        for agent in self.agents.lock().unwrap().iter() {
            agent.send_effects(effects);
        }
    }

    fn add_transfer(&self, agent: Arc<Agent>, id: u32) -> u32 {
        let ours = self
            .next_transfer
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.transfers
            .lock()
            .unwrap()
            .insert(ours, Transfer { agent, id });
        ours
    }

    fn transfer(&self, id: u32) -> Option<(Arc<Agent>, u32)> {
        self.transfers
            .lock()
            .unwrap()
            .get(&id)
            .map(|t| (t.agent.clone(), t.id))
    }

    /// Tells the host that `SessionLocked` changed.
    /// Sends a camera signal to the host.
    async fn emit_camera(&self, id: u32, signal: CameraSignal) {
        let Some(conn) = self.host() else { return };
        let Ok(iface) = conn
            .object_server()
            .interface::<_, CameraIface>(AGENT_PATH)
            .await
        else {
            return;
        };
        let e = iface.signal_emitter();
        let res = match signal {
            CameraSignal::Stream(Some(format)) => {
                tracing::info!(id, format, "signal StreamRequested sent to the host");
                CameraIface::stream_requested(e, id, format).await
            }
            CameraSignal::Stream(None) => {
                tracing::info!(id, "signal StreamStopped sent to the host");
                CameraIface::stream_stopped(e, id).await
            }
            CameraSignal::KeyFrame => CameraIface::key_frame_needed(e, id).await,
            CameraSignal::Control(set, property, mode, value) => {
                tracing::info!(
                    id,
                    set,
                    property,
                    mode,
                    value,
                    "signal ControlRequested sent to the host"
                );
                CameraIface::control_requested(e, id, set, property, mode, value).await
            }
        };
        if let Err(err) = res {
            tracing::warn!(id, "cannot send the camera signal: {err}");
        }
    }

    async fn emit_locked(&self) {
        let Some(conn) = self.host() else { return };
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, AgentIface>(AGENT_PATH)
            .await
        {
            let _ = iface
                .get()
                .await
                .session_locked_changed(iface.signal_emitter())
                .await;
        }
    }

    /// Sends the guest clipboard signals to the host.
    async fn emit_clipboard(&self, grab: Option<(u32, Vec<String>)>) {
        let Some(conn) = self.host() else {
            tracing::debug!("guest clipboard change not sent: no host session");
            return;
        };
        let Ok(iface) = conn
            .object_server()
            .interface::<_, ClipboardIface>(AGENT_PATH)
            .await
        else {
            return;
        };
        let released = grab.is_none();
        if self.guest_released.swap(released, Ordering::Relaxed) && released {
            tracing::debug!("guest clipboard still empty: Released not sent again");
            return;
        }
        let res = match grab {
            Some((serial, mimes)) => {
                tracing::info!(serial, ?mimes, "signal Grabbed sent to the host");
                ClipboardIface::grabbed(iface.signal_emitter(), serial, mimes).await
            }
            None => {
                tracing::info!("signal Released sent to the host");
                ClipboardIface::released(iface.signal_emitter()).await
            }
        };
        if let Err(e) = res {
            tracing::warn!("cannot send the clipboard signal: {e}");
        }
    }
}

/// Forwards the host's clipboard grabs to the active agent, one at a time,
/// so that a release never overtakes its grab.
async fn clip_forwarder(shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<ClipCmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            ClipCmd::Grab { serial, mimes } => {
                if let Some(agent) = shared.current() {
                    let res = agent.session().await.clipboard_grab(serial, mimes).await;
                    if let Err(e) = res {
                        tracing::warn!(agent = agent.id, "clipboard grab not delivered: {e}");
                    }
                }
            }
            ClipCmd::Release => {
                if let Some(agent) = shared.current() {
                    let _ = agent.session().await.clipboard_release().await;
                }
            }
            ClipCmd::Activated { old, new } => {
                if let Some(old) = old {
                    let _ = old.session().await.clipboard_release().await;
                    let _ = old.camera().camera_remove_all().await;
                    let _ = old.drive().drive_remove_all().await;
                }
                // The cameras move to the new user's session: its apps
                // have not started them yet.
                let cameras: Vec<_> = {
                    let mut cams = shared.cameras.lock().unwrap();
                    cams.iter_mut()
                        .map(|(&id, c)| {
                            let was = std::mem::take(&mut c.streaming);
                            (
                                id,
                                c.name.clone(),
                                c.formats.clone(),
                                was,
                                c.controls.clone(),
                            )
                        })
                        .collect()
                };
                for (id, _, _, was, _) in &cameras {
                    if *was {
                        shared.emit_camera(*id, CameraSignal::Stream(None)).await;
                    }
                }
                shared
                    .printers
                    .user_changed(shared.clone(), new.as_ref().map(|a| a.uid));
                if let Some(new) = &new {
                    for (id, name, formats, _, controls) in cameras {
                        if let Err(e) = new.camera().camera_add(id, &name, formats).await {
                            tracing::warn!(id, agent = new.id, "camera not added: {e}");
                        } else if !controls.is_empty() {
                            let _ = new.camera().camera_controls(id, controls).await;
                        }
                    }
                    // The drives too, for the new user only.
                    let drives: Vec<_> = shared
                        .drives
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(&id, d)| (id, d.name.clone(), d.label.clone()))
                        .collect();
                    for (id, name, label) in drives {
                        match new.drive().drive_add(id, &name, &label).await {
                            Ok(path) => {
                                tracing::info!(id, path, agent = new.id, "client drive mounted")
                            }
                            Err(e) => {
                                tracing::warn!(id, agent = new.id, "client drive not mounted: {e}")
                            }
                        }
                    }
                }
                let Some(new) = new else { continue };
                let grab = shared.host_grab.lock().unwrap().clone();
                let session = new.session().await;
                if let Some((serial, mimes)) = grab {
                    let _ = session.clipboard_grab(serial, mimes).await;
                }
                if shared.host().is_some() {
                    let _ = session.announce().await;
                }
            }
        }
    }
}

struct HostSession {
    generation: u64,
    data: mpsc::UnboundedSender<Vec<u8>>,
    established: bool,
}

pub async fn run() -> Result<()> {
    let mouse =
        mouse::spawn().map_err(|e| anyhow::anyhow!("cannot create the uinput pointer: {e}"))?;
    let logind = match logind::Logind::connect().await {
        Ok(l) => Some(Arc::new(l)),
        Err(e) => {
            tracing::warn!("no logind, every session counts as locked: {e}");
            None
        }
    };
    let (shared, clip_rx) = Shared::new(mouse, logind.clone());
    tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
    agents::listen(shared.clone(), &crate::ipc::socket())?;
    shared.printers.cleanup().await;
    printers::listen(shared.clone(), &crate::ipc::print_socket())?;

    let (active_tx, mut active_rx) = mpsc::unbounded_channel();
    if let Some(logind) = logind {
        logind::watch(logind, active_tx);
    }

    let (port, mut events, out) = loop {
        match Port::open(proto::PORT_NAME) {
            Ok(p) => break p,
            Err(e) => {
                tracing::warn!(
                    "cannot open {}: {e}, retrying",
                    crate::channel::port::path(proto::PORT_NAME).display()
                );
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    };
    tracing::info!("port {} opened", proto::PORT_NAME);

    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel::<(u64, zbus::Result<Connection>)>();
    let mut session: Option<HostSession> = None;
    let mut generation = 0u64;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        tokio::select! {
            ev = events.recv() => match ev {
                Some(PortEvent::NewSession) => {
                    generation += 1;
                    port.generation.store(generation, Ordering::Release);
                    if session.is_some() {
                        tracing::info!("new D-Bus handshake {generation}, dropping the previous session");
                    } else {
                        tracing::info!("D-Bus handshake {generation} from the host");
                    }
                    *shared.host.lock().unwrap() = None;
                    shared.reset();
                    let (split, data) = transport::session(generation, out.clone());
                    session = Some(HostSession { generation, data, established: false });
                    let shared = shared.clone();
                    let conn_tx = conn_tx.clone();
                    let g = generation;
                    tokio::spawn(async move {
                        let _ = conn_tx.send((g, build(split, shared).await));
                    });
                }
                Some(PortEvent::Data(bytes)) => {
                    if let Some(s) = &session {
                        let _ = s.data.send(bytes);
                    }
                }
                Some(PortEvent::HostDisconnected) => {
                    tracing::info!("host disconnected, session {generation} closed");
                    generation += 1;
                    port.generation.store(generation, Ordering::Release);
                    *shared.host.lock().unwrap() = None;
                    if session.take().is_some() {
                        shared.reset();
                    }
                }
                None => anyhow::bail!("port reader stopped"),
            },
            Some((g, res)) = conn_rx.recv() => {
                match (&mut session, res) {
                    (Some(s), Ok(conn)) if s.generation == g => {
                        tracing::info!("D-Bus session {g} established");
                        s.established = true;
                        *shared.host.lock().unwrap() = Some(conn);
                        shared.guest_released.store(false, Ordering::Relaxed);
                        // The guest clipboard, for the new host.
                        if let Some(agent) = shared.current() {
                            tokio::spawn(async move {
                                let _ = agent.session().await.announce().await;
                            });
                        }
                    }
                    (Some(s), Err(e)) if s.generation == g => {
                        tracing::warn!("D-Bus handshake {g} failed: {e}");
                        session = None;
                    }
                    _ => {} // stale
                }
            },
            Some(active) = active_rx.recv() => {
                let locked = active.locked;
                *shared.active.lock().unwrap() = active;
                if shared.locked.swap(locked, Ordering::Relaxed) != locked {
                    tracing::info!(locked, "session lock state");
                    if locked {
                        consent::stop_all(&shared, true);
                    }
                    let shared = shared.clone();
                    tokio::spawn(async move { shared.emit_locked().await });
                }
                shared.refresh_current();
            },
            _ = sigterm.recv() => {
                tracing::info!("stopping");
                shared.mouse.send(mouse::Cmd::ReleaseAll);
                // Let the pointer thread release the buttons.
                tokio::time::sleep(Duration::from_millis(50)).await;
                return Ok(());
            },
        }
    }
}

async fn build(split: transport::Split, shared: Arc<Shared>) -> zbus::Result<Connection> {
    zbus::connection::Builder::socket(split)
        .server(zbus::Guid::generate())
        .p2p()
        .auth_mechanism(AuthMechanism::Anonymous)
        .serve_at(AGENT_PATH, AgentIface(shared.clone()))
        .serve_at(AGENT_PATH, MouseIface(shared.clone()))
        .serve_at(AGENT_PATH, ClipboardIface(shared.clone()))
        .serve_at(AGENT_PATH, FileClipboardIface(shared.clone()))
        .serve_at(AGENT_PATH, CameraIface(shared.clone()))
        .serve_at(AGENT_PATH, DriveIface(shared.clone()))
        .serve_at(AGENT_PATH, PrinterIface(shared.clone()))
        .serve_at(AGENT_PATH, DisplayIface(shared.clone()))
        .serve_at(AGENT_PATH, FileTransferIface(shared.clone()))
        .serve_at(AGENT_PATH, ConsentIface(shared))
        .build()
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::framer::{FrameOut, Framer};

    /// A host client talking to the daemon through the framer and the
    /// transport, as on the real port.
    /// The host's clipboard: always `text`.
    struct FakeHost(String);

    #[zbus::interface(name = "fr.ameleo.Host.Clipboard1")]
    impl FakeHost {
        fn request(&self, _serial: u32, mimes: Vec<String>) -> (String, Vec<u8>) {
            if mimes[0] == proto::mime::FILE_LIST {
                // One file, `hello.txt`, whose content is the text.
                let entry = crate::session::filelist::Entry {
                    name: "hello.txt".into(),
                    attributes: 0x20,
                    size: self.0.len() as u64,
                    write_time: 0,
                    path: Default::default(),
                };
                return (mimes[0].clone(), crate::session::filelist::encode(&[entry]));
            }
            (mimes[0].clone(), self.0.as_bytes().to_vec())
        }
    }

    /// The host's files: the text of [`FakeHost`], as file 0.
    struct FakeHostFiles(String);

    #[zbus::interface(name = "fr.ameleo.Host.FileClipboard1")]
    impl FakeHostFiles {
        fn lock_clip_data(&self, _id: u32) {}
        fn unlock_clip_data(&self, _id: u32) {}
        fn file_contents(
            &self,
            _lindex: i32,
            _flags: u32,
            position: u64,
            requested: u32,
            _clip_data_id: u32,
            _has_clip_data_id: bool,
        ) -> Vec<u8> {
            let data = self.0.as_bytes();
            let start = (position as usize).min(data.len());
            let end = (start + requested as usize).min(data.len());
            data[start..end].to_vec()
        }
    }

    /// A client drive: a temporary directory, as a Windows client's
    /// RDPDR would serve it.
    #[derive(Default)]
    struct FakeDrive {
        root: std::path::PathBuf,
        files: std::sync::Mutex<HashMap<u32, FakeOpen>>,
        next: AtomicU32,
    }

    /// Path, file (not for folders), attributes readable, delete on close.
    type FakeOpen = (std::path::PathBuf, Option<std::fs::File>, bool, bool);

    const NOT_FOUND: u32 = 0xC000_0034;
    const COLLISION: u32 = 0xC000_0035;

    impl FakeDrive {
        fn path(&self, p: &str) -> std::path::PathBuf {
            self.root.join(p.replace('\\', "/"))
        }

        fn entry(path: &std::path::Path) -> proto::drive::Entry {
            let m = std::fs::metadata(path).unwrap();
            let t = |t: std::io::Result<std::time::SystemTime>| {
                t.ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| 116_444_736_000_000_000 + (d.as_nanos() / 100) as u64)
            };
            let readonly = m.permissions().readonly() as u32;
            (
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                if m.is_dir() { 0x10 } else { 0x20 } | readonly,
                if m.is_dir() { 0 } else { m.len() },
                t(m.created()),
                t(m.accessed()),
                t(m.modified()),
                t(m.modified()),
            )
        }
    }

    #[zbus::interface(name = "fr.ameleo.Host.Drive1")]
    impl FakeDrive {
        #[allow(clippy::too_many_arguments)]
        fn open(
            &self,
            _drive_id: u32,
            path: &str,
            access: u32,
            _attributes: u32,
            _share: u32,
            disposition: u32,
            options: u32,
        ) -> (u32, u32, u32) {
            let full = self.path(path);
            let exists = full.exists();
            let dir = options & 1 != 0 || full.is_dir();
            let information = match (disposition, exists) {
                (1 | 4, false) => return (NOT_FOUND, 0, 0),
                (2, true) => return (COLLISION, 0, 0),
                (1 | 3, true) => 1,
                (4 | 5, true) => 3,
                _ => 2,
            };
            if dir && !exists {
                std::fs::create_dir(&full).unwrap();
            }
            let file = (!dir).then(|| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(access & 0x4000_0000 != 0)
                    .create(!exists)
                    .truncate(information == 3)
                    .open(&full)
                    .unwrap()
            });
            let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
            self.files
                .lock()
                .unwrap()
                .insert(id, (full, file, access & 0x80 != 0, false));
            (0, id, information)
        }

        fn close(&self, _drive_id: u32, file_id: u32) -> u32 {
            if let Some((path, _, _, true)) = self.files.lock().unwrap().remove(&file_id) {
                if path.is_dir() {
                    std::fs::remove_dir(path).unwrap();
                } else {
                    std::fs::remove_file(path).unwrap();
                }
            }
            0
        }

        fn read(&self, _drive_id: u32, file_id: u32, offset: u64, length: u32) -> (u32, Vec<u8>) {
            use std::os::unix::fs::FileExt;
            let files = self.files.lock().unwrap();
            let f = files[&file_id].1.as_ref().unwrap();
            let mut buf = vec![0; length as usize];
            let n = f.read_at(&mut buf, offset).unwrap();
            if n == 0 && length > 0 {
                return (0xC000_0011, Vec::new());
            }
            buf.truncate(n);
            (0, buf)
        }

        fn write(&self, _drive_id: u32, file_id: u32, offset: u64, data: Vec<u8>) -> (u32, u32) {
            use std::os::unix::fs::FileExt;
            let files = self.files.lock().unwrap();
            files[&file_id]
                .1
                .as_ref()
                .unwrap()
                .write_all_at(&data, offset)
                .unwrap();
            (0, data.len() as u32)
        }

        fn flush(&self, _drive_id: u32, _file_id: u32) -> u32 {
            0
        }

        fn query(&self, _drive_id: u32, file_id: u32) -> (u32, proto::drive::Entry) {
            let files = self.files.lock().unwrap();
            let f = &files[&file_id];
            // As Windows: reading the attributes needs FILE_READ_ATTRIBUTES.
            if !f.2 {
                return (0xC000_0022, Default::default());
            }
            (0, Self::entry(&f.0))
        }

        fn set_basic(
            &self,
            _drive_id: u32,
            file_id: u32,
            attributes: u32,
            _c: u64,
            _a: u64,
            _w: u64,
        ) -> u32 {
            if attributes != 0 {
                let path = self.files.lock().unwrap()[&file_id].0.clone();
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_readonly(attributes & 1 != 0);
                std::fs::set_permissions(path, perms).unwrap();
            }
            0
        }

        fn set_size(&self, _drive_id: u32, file_id: u32, size: u64, allocation: bool) -> u32 {
            if !allocation {
                let files = self.files.lock().unwrap();
                files[&file_id].1.as_ref().unwrap().set_len(size).unwrap();
            }
            0
        }

        fn set_delete(&self, _drive_id: u32, file_id: u32, delete: bool) -> u32 {
            let mut files = self.files.lock().unwrap();
            let f = files.get_mut(&file_id).unwrap();
            if delete && f.0.is_dir() && std::fs::read_dir(&f.0).unwrap().next().is_some() {
                return 0xC000_0101;
            }
            f.3 = delete;
            0
        }

        fn rename(&self, _drive_id: u32, file_id: u32, new_path: &str, replace: bool) -> u32 {
            let to = self.path(new_path);
            if !replace && to.exists() {
                return COLLISION;
            }
            let mut files = self.files.lock().unwrap();
            let f = files.get_mut(&file_id).unwrap();
            std::fs::rename(&f.0, &to).unwrap();
            f.0 = to;
            0
        }

        fn list(&self, _drive_id: u32, path: &str) -> (u32, Vec<proto::drive::Entry>) {
            match std::fs::read_dir(self.path(path)) {
                Ok(d) => (0, d.map(|e| Self::entry(&e.unwrap().path())).collect()),
                Err(_) => (NOT_FOUND, Vec::new()),
            }
        }

        fn volume(&self, _drive_id: u32) -> (u32, u64, u64, String, String) {
            (0, 1 << 30, 1 << 29, "TEST".into(), "NTFS".into())
        }
    }

    /// The host's printers: the jobs it got, `(printer, job, format, title,
    /// ticket, document, ended)`.
    type FakeJob = (u32, u32, String, String, String, Vec<u8>, bool);
    #[derive(Clone, Default)]
    struct FakePrinters(Arc<Mutex<Vec<FakeJob>>>, Arc<Mutex<Vec<u32>>>);

    #[zbus::interface(name = "fr.ameleo.Host.Printer1")]
    impl FakePrinters {
        fn begin_job(
            &self,
            printer_id: u32,
            job_id: u32,
            format: &str,
            title: &str,
            _user: &str,
            ticket: &str,
        ) {
            self.0.lock().unwrap().push((
                printer_id,
                job_id,
                format.into(),
                title.into(),
                ticket.into(),
                Vec::new(),
                false,
            ));
        }
        /// A job titled `slow` takes a second per chunk.
        async fn write_job(&self, job_id: u32, data: Vec<u8>) {
            let slow = {
                let mut jobs = self.0.lock().unwrap();
                let j = jobs.iter_mut().find(|j| j.1 == job_id).unwrap();
                j.5.extend(data);
                j.3 == "slow"
            };
            if slow {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        fn end_job(&self, job_id: u32) {
            let mut jobs = self.0.lock().unwrap();
            jobs.iter_mut().find(|j| j.1 == job_id).unwrap().6 = true;
        }
        fn abort_job(&self, job_id: u32) {
            self.1.lock().unwrap().push(job_id);
        }
        fn document_properties(&self, _p: u32, _r: u32, _t: &str) {}
    }

    async fn host_client(shared: Arc<Shared>) -> Connection {
        let (g_out_tx, mut g_out_rx) = mpsc::channel(64);
        let (c_out_tx, mut c_out_rx) = mpsc::channel(64);
        let (gsplit, g_in) = transport::session(1, g_out_tx);
        let (csplit, c_in) = transport::session(1, c_out_tx);
        tokio::spawn(async move {
            let mut framer = Framer::default();
            while let Some((_, bytes)) = c_out_rx.recv().await {
                framer.feed(&bytes, |o| {
                    if let FrameOut::Bytes(b) = o {
                        let _ = g_in.send(b.to_vec());
                    }
                });
            }
        });
        tokio::spawn(async move {
            while let Some((_, bytes)) = g_out_rx.recv().await {
                let _ = c_in.send(bytes);
            }
        });
        let server = tokio::spawn(build(gsplit, shared.clone()));
        let client = zbus::connection::Builder::socket(csplit)
            .p2p()
            .auth_mechanism(AuthMechanism::Anonymous)
            .serve_at(proto::HOST_PATH, FakeHost("hello from the host".into()))
            .serve_at(
                proto::HOST_PATH,
                FakeHostFiles("hello from the host".into()),
            )
            .serve_at(
                proto::HOST_PATH,
                FakeDrive {
                    root: std::env::temp_dir()
                        .join(format!("ada-client-drive-{}", std::process::id())),
                    ..Default::default()
                },
            )
            .serve_at(proto::HOST_PATH, FakePrinters::default())
            .build()
            .await
            .unwrap();
        let conn = server.await.unwrap().unwrap();
        *shared.host.lock().unwrap() = Some(conn);
        client
    }

    #[tokio::test]
    async fn host_to_session_agent() {
        let (shared, clip_rx) = Shared::new(MouseHandle::detached(), None);
        tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
        let host = host_client(shared.clone()).await;
        let cache = zbus::proxy::CacheProperties::No;

        let agent = proto::AgentProxy::builder(&host)
            .cache_properties(cache)
            .build()
            .await
            .unwrap();
        assert_eq!(agent.version().await.unwrap(), env!("CARGO_PKG_VERSION"));
        assert!(
            agent
                .channels()
                .await
                .unwrap()
                .contains(&proto::iface::FILE_TRANSFER.to_string())
        );
        // No user session yet: locked.
        assert!(agent.session_locked().await.unwrap());

        let cb = proto::ClipboardProxy::builder(&host)
            .cache_properties(cache)
            .build()
            .await
            .unwrap();
        cb.set_max_size(4096).await.unwrap();
        assert_eq!(cb.max_size().await.unwrap(), 4096);
        let err = cb
            .request(vec![proto::mime::TEXT.into()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SessionLocked"), "{err}");

        let ft = proto::FileTransferProxy::builder(&host)
            .cache_properties(cache)
            .build()
            .await
            .unwrap();
        let err = ft.write(42, vec![0; 10]).await.unwrap_err();
        assert!(err.to_string().contains("NotFound"), "{err}");

        // The user logs in, its session agent connects.
        let uid = rustix::process::getuid().as_raw();
        *shared.active.lock().unwrap() = logind::Active {
            id: "1".into(),
            uid: Some(uid),
            locked: false,
            user: true,
        };
        shared.locked.store(false, Ordering::Relaxed);
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        tokio::spawn(agents::serve(shared.clone(), 1, a));
        let _agent_conn = crate::session::test_agent(b, Some(vec!["text/plain".into()])).await;
        for _ in 0..100 {
            if shared.current().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(shared.current().is_some(), "agent not active");

        // The request reaches the agent, whose error kind comes back.
        let err = cb
            .request(vec![proto::mime::TEXT.into()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("NoData"), "{err}");
        assert!(err.to_string().contains("no clipboard access"), "{err}");

        // Bad names are refused by the agent, as InvalidArgument.
        let err = ft.start("../x", 1).await.unwrap_err();
        assert!(err.to_string().contains("InvalidArgument"), "{err}");

        // Camera formats are checked before anything is created.
        let cam = proto::CameraProxy::builder(&host)
            .cache_properties(cache)
            .build()
            .await
            .unwrap();
        for formats in [
            vec![],
            vec![(641, 480, 30, 1)],
            vec![(7680, 4320, 30, 1)],
            vec![(640, 480, 0, 1)],
        ] {
            let err = cam.add_camera(1, "bad", formats).await.unwrap_err();
            assert!(err.to_string().contains("InvalidArgument"), "{err}");
        }
    }

    #[tokio::test]
    async fn released_is_not_repeated() {
        use futures_util::StreamExt;
        let (shared, _clip_rx) = Shared::new(MouseHandle::detached(), None);
        let host = host_client(shared.clone()).await;
        let cb = proto::ClipboardProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let mut released = cb.receive_released().await.unwrap();
        let mut grabbed = cb.receive_grabbed().await.unwrap();
        shared.emit_clipboard(None).await;
        shared.emit_clipboard(None).await;
        shared
            .emit_clipboard(Some((1, vec![proto::mime::TEXT.into()])))
            .await;
        shared.emit_clipboard(None).await;
        // A new active agent says it again, even if empty.
        shared.guest_released.store(false, Ordering::Relaxed);
        shared.emit_clipboard(None).await;
        let wait = Duration::from_millis(200);
        let mut count = 0;
        while tokio::time::timeout(wait, released.next()).await.is_ok() {
            count += 1;
        }
        assert_eq!(count, 3);
        assert!(tokio::time::timeout(wait, grabbed.next()).await.is_ok());
    }

    type Log = Arc<Mutex<Vec<String>>>;

    struct FakeHostConsent(Log);

    #[zbus::interface(name = "fr.ameleo.Host.Consent1")]
    impl FakeHostConsent {
        fn answered(&self, id: u32, granted: bool) {
            self.0
                .lock()
                .unwrap()
                .push(format!("answered {id} {granted}"));
        }
        fn stopped(&self, id: u32) {
            self.0.lock().unwrap().push(format!("stopped {id}"));
        }
    }

    struct FakeSessionConsent(Log);

    #[zbus::interface(name = "fr.ameleo.DisplayAgent.Consent1")]
    impl FakeSessionConsent {
        fn ask(&self, id: u32, kind: u32, who: String, timeout_secs: u32) {
            self.0
                .lock()
                .unwrap()
                .push(format!("ask {id} {kind} {who} {timeout_secs}"));
        }
        fn withdraw(&self, id: u32) {
            self.0.lock().unwrap().push(format!("withdraw {id}"));
        }
        fn show(&self, granted: Vec<(u32, u32, String)>) {
            self.0.lock().unwrap().push(format!("show {granted:?}"));
        }
    }

    /// Waits until `log` holds `line`, and empties it.
    async fn expect(log: &Log, line: &str) {
        for _ in 0..200 {
            {
                let mut l = log.lock().unwrap();
                if l.iter().any(|x| x == line) {
                    l.clear();
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{line:?} not in {:?}", log.lock().unwrap());
    }

    #[tokio::test]
    async fn consent() {
        let (shared, clip_rx) = Shared::new(MouseHandle::detached(), None);
        tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
        let host = host_client(shared.clone()).await;
        let host_log = Log::default();
        host.object_server()
            .at(proto::HOST_PATH, FakeHostConsent(host_log.clone()))
            .await
            .unwrap();
        let consent = proto::ConsentProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();

        // Locked, no agent: refused at once. An unknown kind is an error.
        consent.ask(1, proto::consent::VIEW, "Alice").await.unwrap();
        expect(&host_log, "answered 1 false").await;
        let err = consent.ask(9, 7, "Alice").await.unwrap_err();
        assert!(err.to_string().contains("InvalidArgument"), "{err}");

        // The user's session agent.
        *shared.active.lock().unwrap() = logind::Active {
            id: "1".into(),
            uid: Some(rustix::process::getuid().as_raw()),
            locked: false,
            user: true,
        };
        shared.locked.store(false, Ordering::Relaxed);
        let agent_log = Log::default();
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        tokio::spawn(agents::serve(shared.clone(), 1, a));
        let agent_conn = zbus::connection::Builder::unix_stream(b.into_std().unwrap())
            .p2p()
            .serve_at(
                crate::ipc::SESSION_PATH,
                FakeSessionConsent(agent_log.clone()),
            )
            .build()
            .await
            .unwrap();
        let daemon = crate::ipc::DaemonProxy::builder(&agent_conn)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        for _ in 0..100 {
            if shared.current().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Asked of the user; a second request meanwhile is refused.
        consent
            .ask(2, proto::consent::VIEW, "Al\nice")
            .await
            .unwrap();
        expect(&agent_log, "ask 2 1 Alice 30").await;
        consent.ask(3, proto::consent::VIEW, "Bob").await.unwrap();
        expect(&host_log, "answered 3 false").await;
        // An answer to another request counts for nothing.
        daemon.consent_answer(3, true).await.unwrap();
        daemon.consent_answer(2, true).await.unwrap();
        expect(&host_log, "answered 2 true").await;
        expect(&agent_log, r#"show [(2, 1, "Alice")]"#).await;

        // Control, then taken back: the view stays.
        consent
            .ask(4, proto::consent::CONTROL, "Alice")
            .await
            .unwrap();
        expect(&agent_log, "ask 4 2 Alice 30").await;
        daemon.consent_answer(4, true).await.unwrap();
        expect(&agent_log, r#"show [(2, 1, "Alice"), (4, 2, "Alice")]"#).await;
        daemon.consent_stop(true).await.unwrap();
        expect(&host_log, "stopped 4").await;
        expect(&agent_log, r#"show [(2, 1, "Alice")]"#).await;

        // Ended by the host: nothing told back.
        consent.end(2).await.unwrap();
        expect(&agent_log, "show []").await;

        // A request withdrawn by the host.
        consent.ask(5, proto::consent::VIEW, "Bob").await.unwrap();
        expect(&agent_log, "ask 5 1 Bob 30").await;
        consent.end(5).await.unwrap();
        expect(&agent_log, "withdraw 5").await;
        daemon.consent_answer(5, true).await.unwrap();

        // The client goes away: every consent stops.
        consent.ask(6, proto::consent::VIEW, "Bob").await.unwrap();
        expect(&agent_log, "ask 6 1 Bob 30").await;
        daemon.consent_answer(6, true).await.unwrap();
        expect(&host_log, "answered 6 true").await;
        proto::AgentProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap()
            .reset()
            .await
            .unwrap();
        expect(&host_log, "stopped 6").await;
        assert!(
            !host_log.lock().unwrap().iter().any(|l| l.contains(" 5 ")),
            "withdrawn request answered"
        );
    }

    /// The real session agent on this desktop: `cargo build && cargo test -- --ignored`
    /// in a Wayland session with wl-clipboard. Changes the clipboard.
    #[tokio::test]
    #[ignore]
    async fn live_session_agent() {
        use futures_util::StreamExt;
        let (shared, clip_rx) = Shared::new(MouseHandle::detached(), None);
        tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
        let host = host_client(shared.clone()).await;
        *shared.active.lock().unwrap() = logind::Active {
            id: "1".into(),
            uid: Some(rustix::process::getuid().as_raw()),
            locked: false,
            user: true,
        };
        shared.locked.store(false, Ordering::Relaxed);
        let sock = std::env::temp_dir().join(format!("ada-live-{}.sock", std::process::id()));
        agents::listen(shared.clone(), &sock).unwrap();
        let runtime = std::env::temp_dir().join(format!("ada-live-run-{}", std::process::id()));
        std::fs::create_dir_all(&runtime).unwrap();
        let wayland = std::path::Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap())
            .join(std::env::var_os("WAYLAND_DISPLAY").unwrap());
        let mut child = tokio::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/debug/ameleo-display-agent"
        ))
        .arg("session")
        .env("AMELEO_DISPLAY_AGENT_SOCKET", &sock)
        // Its own runtime directory, for its FUSE mount; the compositor
        // by its full path.
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("WAYLAND_DISPLAY", &wayland)
        .env(
            "PIPEWIRE_RUNTIME_DIR",
            std::env::var_os("XDG_RUNTIME_DIR").unwrap(),
        )
        .env("AMELEO_DISPLAY_AGENT_LOG", "debug")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
        for _ in 0..300 {
            if shared
                .current()
                .is_some_and(|a| !a.layout.lock().unwrap().is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let agent = shared.current().expect("session agent connected");
        let layout = agent.layout.lock().unwrap().clone();
        eprintln!("layout: {layout:?}");
        assert!(!layout.is_empty());

        // Host to guest: the host copies, a guest app pastes.
        let cb = proto::ClipboardProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let mut grabbed = cb.receive_grabbed().await.unwrap();
        cb.grab(7, vec![proto::mime::TEXT.into()]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let out = tokio::process::Command::new("wl-paste")
            .args(["-n", "-t", "text/plain;charset=utf-8"])
            .output()
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hello from the host");

        // Guest to host: a guest app copies, the host is told and reads it.
        // wl-copy stays in the background to serve the copy: no pipes.
        let status = tokio::process::Command::new("wl-copy")
            .arg("hello from the guest")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let sig = tokio::time::timeout(Duration::from_secs(3), grabbed.next())
            .await
            .expect("Grabbed signal")
            .unwrap();
        eprintln!("grabbed: {:?}", sig.args().unwrap().mimes);
        let (mime, data) = cb.request(vec![proto::mime::TEXT.into()]).await.unwrap();
        assert_eq!(mime, proto::mime::TEXT);
        assert_eq!(String::from_utf8_lossy(&data), "hello from the guest");

        // Host files pasted in the guest, through FUSE.
        cb.grab(8, vec![proto::mime::FILE_LIST.into()])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let out = tokio::process::Command::new("wl-paste")
            .args(["-n", "-t", "text/uri-list"])
            .output()
            .await
            .unwrap();
        let paths = crate::session::filelist::parse_uri_list(&out.stdout);
        eprintln!("pasted: {paths:?}");
        assert_eq!(paths.len(), 1);
        assert!(paths[0].starts_with(&runtime));
        let content = tokio::fs::read_to_string(&paths[0]).await.unwrap();
        assert_eq!(content, "hello from the host");
        // Writable once copied: file managers keep the mode.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&paths[0]).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);

        // A client camera, opened by an app through PipeWire.
        let cam = proto::CameraProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let mut requested = cam.receive_stream_requested().await.unwrap();
        let mut stopped = cam.receive_stream_stopped().await.unwrap();
        cam.add_camera(5, "ameleo live test camera", vec![(320, 240, 30, 1)])
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let received = runtime.join("camera.i420");
        let mut app = tokio::process::Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                "target-object=ameleo-camera-5",
                // What camera apps say about their stream: WirePlumber
                // only gives a video source to a video stream.
                "stream-properties=props,media.type=Video,media.category=Capture,media.role=Camera",
                "num-buffers=10",
                "!",
                "filesink",
                &format!("location={}", received.display()),
            ])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let sig = tokio::time::timeout(Duration::from_secs(5), requested.next())
            .await
            .expect("StreamRequested")
            .unwrap();
        let args = sig.args().unwrap();
        assert_eq!((args.id, args.format), (5, 0));
        // The host's stream: H.264 from the same library.
        let api = crate::session::camera::load_openh264().unwrap();
        let mut encoder = openh264::encoder::Encoder::with_api_config(
            api,
            openh264::encoder::EncoderConfig::new(),
        )
        .unwrap();
        let picture = openh264::formats::YUVBuffer::new(320, 240);
        let done = async {
            loop {
                let au = encoder.encode(&picture).unwrap().to_vec();
                cam.push_frame(5, 0, au).await.unwrap();
                tokio::time::sleep(Duration::from_millis(33)).await;
            }
        };
        let status = tokio::select! {
            s = app.wait() => s.unwrap(),
            _ = done => unreachable!(),
            _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("no pictures reached the app"),
        };
        assert!(status.success(), "{status}");
        // Ten whole decoded pictures, not empty buffers.
        let pictures = std::fs::read(&received).unwrap();
        assert_eq!(pictures.len(), 10 * 320 * 240 * 3 / 2);
        let sig = tokio::time::timeout(Duration::from_secs(5), stopped.next())
            .await
            .expect("StreamStopped")
            .unwrap();
        assert_eq!(sig.args().unwrap().id, 5);
        cam.remove_camera(5).await.unwrap();

        // Guest files copied for the host.
        let dir = std::env::temp_dir().join(format!("ada-live-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("g.txt"), b"guest file").unwrap();
        let uri = crate::session::filelist::file_uri(&dir.join("g.txt"));
        let status = tokio::process::Command::new("wl-copy")
            .args(["-t", "text/uri-list", &uri])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let sig = tokio::time::timeout(Duration::from_secs(3), grabbed.next())
            .await
            .expect("Grabbed signal")
            .unwrap();
        assert!(
            sig.args()
                .unwrap()
                .mimes
                .contains(&proto::mime::FILE_LIST.to_string())
        );
        let (_, list) = cb
            .request(vec![proto::mime::FILE_LIST.into()])
            .await
            .unwrap();
        let entries = crate::session::filelist::decode(&list).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "g.txt");
        let fc = proto::FileClipboardProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        fc.lock_clip_data(1).await.unwrap();
        let data = fc
            .file_contents(0, proto::file_contents::RANGE, 6, 100, 1, true)
            .await
            .unwrap();
        assert_eq!(data, b"file");
        fc.unlock_clip_data(1).await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = std::fs::remove_file(&sock);
        let _ = std::process::Command::new("fusermount3")
            .args(["-u", "-z"])
            .arg(runtime.join("ameleo-display-agent/clipboard"))
            .status();
        let _ = std::fs::remove_dir_all(&runtime);
        let _ = std::process::Command::new("wl-copy")
            .arg("--clear")
            .status();
    }

    /// A client drive mounted by a session agent, used through the mount:
    /// needs /dev/fuse and fusermount3.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn client_drive() {
        let (shared, clip_rx) = Shared::new(MouseHandle::detached(), None);
        tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
        let host = host_client(shared.clone()).await;
        let client = std::env::temp_dir().join(format!("ada-client-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&client);
        std::fs::create_dir_all(client.join("docs")).unwrap();
        std::fs::write(client.join("docs/readme.txt"), b"from the client").unwrap();

        *shared.active.lock().unwrap() = logind::Active {
            id: "1".into(),
            uid: Some(rustix::process::getuid().as_raw()),
            locked: false,
            user: true,
        };
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        tokio::spawn(agents::serve(shared.clone(), 1, a));
        let _agent = crate::session::test_agent(b, None).await;
        for _ in 0..100 {
            if shared.current().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let drive = proto::DriveProxy::builder(&host)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .unwrap();
        let mount = std::path::PathBuf::from(drive.add_drive(4, "C", "C on test").await.unwrap());
        assert!(mount.ends_with("C on test"), "{}", mount.display());

        let m = mount.clone();
        let c = client.clone();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            // Read a client file.
            assert_eq!(
                std::fs::read(m.join("docs/readme.txt")).unwrap(),
                b"from the client"
            );
            assert!(std::fs::metadata(m.join("missing")).is_err());
            // Write a new one, larger than one request, and append.
            let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
            std::fs::write(m.join("docs/big.bin"), &big).unwrap();
            assert_eq!(std::fs::read(c.join("docs/big.bin")).unwrap(), big);
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(m.join("docs/readme.txt"))
                .unwrap();
            f.write_all(b"!").unwrap();
            drop(f);
            assert_eq!(
                std::fs::read(c.join("docs/readme.txt")).unwrap(),
                b"from the client!"
            );
            // Folders, renames, listing, truncation.
            std::fs::create_dir(m.join("new")).unwrap();
            std::fs::rename(m.join("docs/big.bin"), m.join("new/moved.bin")).unwrap();
            assert!(c.join("new/moved.bin").exists());
            let mut names: Vec<_> = std::fs::read_dir(m.join("new"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, ["moved.bin"]);
            std::fs::OpenOptions::new()
                .write(true)
                .open(m.join("new/moved.bin"))
                .unwrap()
                .set_len(10)
                .unwrap();
            assert_eq!(
                std::fs::metadata(m.join("new/moved.bin")).unwrap().len(),
                10
            );
            // A file saved by replacing it, as editors do.
            std::fs::write(m.join("docs/.readme.tmp"), b"saved").unwrap();
            std::fs::rename(m.join("docs/.readme.tmp"), m.join("docs/readme.txt")).unwrap();
            assert_eq!(std::fs::read(m.join("docs/readme.txt")).unwrap(), b"saved");
            // Read-only, as the client's attribute.
            let mut p = std::fs::metadata(m.join("docs/readme.txt"))
                .unwrap()
                .permissions();
            p.set_readonly(true);
            std::fs::set_permissions(m.join("docs/readme.txt"), p).unwrap();
            assert!(
                std::fs::metadata(c.join("docs/readme.txt"))
                    .unwrap()
                    .permissions()
                    .readonly()
            );
            let mut p = std::fs::metadata(m.join("docs/readme.txt"))
                .unwrap()
                .permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            std::fs::set_permissions(m.join("docs/readme.txt"), p).unwrap();
            // Deletions; a folder with files stays.
            assert!(std::fs::remove_dir(m.join("new")).is_err());
            std::fs::remove_file(m.join("new/moved.bin")).unwrap();
            std::fs::remove_dir(m.join("new")).unwrap();
            assert!(!c.join("new").exists());
            // Volume size.
            let st = rustix::fs::statvfs(&m).unwrap();
            assert_eq!(st.f_blocks * st.f_frsize, 1 << 30);
        })
        .await
        .unwrap();

        // A change made on the client shows at once.
        std::fs::write(client.join("docs/later.txt"), b"x").unwrap();
        drive
            .changed(
                4,
                vec![(proto::drive::action::ADDED, "docs\\later.txt".into())],
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let m = mount.clone();
        tokio::task::spawn_blocking(move || assert!(m.join("docs/later.txt").exists()))
            .await
            .unwrap();

        drive.remove_drive(4).await.unwrap();
        for _ in 0..100 {
            if !mount.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!mount.exists(), "unmounted and removed");
        std::fs::remove_dir_all(&client).unwrap();
    }

    /// A job through the real CUPS backend (as CUPS runs it) to the host,
    /// without CUPS: needs `gs` and `cargo build`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn client_printer_job() {
        use std::io::Read;
        let (shared, clip_rx) = Shared::new(MouseHandle::detached(), None);
        tokio::spawn(clip_forwarder(shared.clone(), clip_rx));
        let host = host_client(shared.clone()).await;
        let caps = printcaps::Caps::new(printcaps::tests::CAPS, printcaps::tests::TICKET).unwrap();
        shared.printers.insert_for_test(7, "Test_Printer", caps);
        let dir = std::env::temp_dir().join(format!("ada-print-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("print.sock");
        printers::listen(shared.clone(), &sock).unwrap();

        let pdf = dir.join("job.pdf");
        let ok = std::process::Command::new("gs")
            .args(["-q", "-dSAFER", "-dBATCH", "-dNOPAUSE", "-sDEVICE=pdfwrite"])
            .arg(format!("-sOutputFile={}", pdf.display()))
            .args([
                "-c",
                "/Helvetica findfont 30 scalefont setfont 72 700 moveto (ameleo) show showpage",
            ])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let out = tokio::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/debug/ameleo-display-agent"
        ))
        .arg("cups-backend")
        .args([
            "12",
            "mike",
            "Rapport",
            "1",
            "PageSize=A4 Duplex=DuplexNoTumble job-uuid=urn:x",
        ])
        .arg(&pdf)
        .env("DEVICE_URI", "ameleo:/Test_Printer")
        .env("TMPDIR", &dir)
        .env("AMELEO_DISPLAY_AGENT_PRINT_SOCKET", &sock)
        .output()
        .await
        .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        eprintln!("{err}");
        assert!(out.status.success(), "{err}");

        // What the host got.
        let printer = host
            .object_server()
            .interface::<_, FakePrinters>(proto::HOST_PATH)
            .await
            .unwrap();
        let jobs = printer.get().await.0.lock().unwrap().clone();
        assert_eq!(jobs.len(), 1);
        let (id, _, format, title, ticket, doc, ended) = &jobs[0];
        assert_eq!(
            (*id, format.as_str(), title.as_str(), *ended),
            (7, "application/oxps", "Rapport", true)
        );
        assert!(ticket.contains("psk:ISOA4") && ticket.contains("psk:TwoSidedLongEdge"));
        // AMELEO_PRINT_DUMP: where to keep the document, to look at it.
        if let Ok(path) = std::env::var("AMELEO_PRINT_DUMP") {
            std::fs::write(path, doc).unwrap();
        }
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(doc.as_slice())).unwrap();
        let mut pt = String::new();
        zip.by_name("Metadata/Job_PT.xml")
            .unwrap()
            .read_to_string(&mut pt)
            .unwrap();
        assert_eq!(&pt, ticket);
        // The text as outlines (curves), not as rectangles.
        let mut page = String::new();
        zip.by_name("Documents/1/Pages/1.fpage")
            .unwrap()
            .read_to_string(&mut page)
            .unwrap();
        assert!(page.contains(" C "), "text not drawn as outlines");
        // Its temporary files are gone (the PDF and the socket stay).
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");

        // CUPS cancels a job: it kills the backend, the host drops the job.
        let big = dir.join("big.pdf");
        let ok = std::process::Command::new("gs")
            .args(["-q", "-dSAFER", "-dBATCH", "-dNOPAUSE", "-sDEVICE=pdfwrite"])
            .arg(format!("-sOutputFile={}", big.display()))
            .args([
                "-c",
                "1 1 30 { pop 0 1 500 { 0 moveto 600 800 rlineto stroke } for showpage } for",
            ])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let mut backend = tokio::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/debug/ameleo-display-agent"
        ))
        .arg("cups-backend")
        .args(["14", "mike", "slow", "1", ""])
        .arg(&big)
        .env("DEVICE_URI", "ameleo:/Test_Printer")
        .env("TMPDIR", &dir)
        .env("AMELEO_DISPLAY_AGENT_PRINT_SOCKET", &sock)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
        let fake = printer.get().await;
        let (jobs, aborted) = (fake.0.clone(), fake.1.clone());
        drop(fake);
        for _ in 0..300 {
            if jobs.lock().unwrap().iter().any(|j| j.3 == "slow") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // As CUPS does.
        let pid = rustix::process::Pid::from_raw(backend.id().unwrap() as i32).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
        let _ = backend.wait().await;
        for _ in 0..100 {
            if !aborted.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let slow = jobs
            .lock()
            .unwrap()
            .iter()
            .find(|j| j.3 == "slow")
            .cloned()
            .unwrap();
        assert_eq!(*aborted.lock().unwrap(), [slow.1], "the job is aborted");
        assert!(!slow.6, "and not ended");
        let _ = std::fs::remove_file(&big);
        // The backend left nothing behind.
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 2, "{left:?}");

        // A queue that is not a client printer.
        let out = tokio::process::Command::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/target/debug/ameleo-display-agent"
        ))
        .arg("cups-backend")
        .args(["13", "mike", "x", "1", ""])
        .arg(&pdf)
        .env("DEVICE_URI", "ameleo:/Other")
        .env("TMPDIR", &dir)
        .env("AMELEO_DISPLAY_AGENT_PRINT_SOCKET", &sock)
        .output()
        .await
        .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("ERROR: no client printer for Other")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
