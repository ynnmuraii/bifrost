//! A single bounded transfer per node. GUI handles are local, random and
//! unrelated to the wire offer id: a delayed click cannot accept a new offer.
use super::{NodeId, Session};
use crate::files::{self, Completion, Issue, Progress, Work};
use protocol::{
    ipc::{self, FileChoice, FilePhase as Phase, FileTransfer},
    wire::{self, file_control::Body, FileControl, FileStop},
};
use std::future::Future;
use std::{
    collections::BTreeMap,
    net::IpAddr,
    path::Path,
    sync::{atomic::Ordering, Arc},
};
use transport::{files::Route, LinkHandle};

const WAIT_MS: u64 = 60_000;
const JOB_MS: u64 = 180_000;

struct Peer {
    link: LinkHandle,
    remote: IpAddr,
    next_offer: u64,
}
struct Active {
    peer: NodeId,
    id: [u8; 16],
    report: FileTransfer,
    offer: Option<wire::FileOffer>,
    source: Option<files::Source>,
    deadline: u64,
    progress: Arc<Progress>,
    task: Option<tokio::task::JoinHandle<Work>>,
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            let _ = self.progress.cancel();
            task.abort();
        }
    }
}
impl Active {
    fn new(
        peer: NodeId,
        id: [u8; 16],
        name: String,
        incoming: bool,
        now: u64,
    ) -> Result<Self, &'static str> {
        let handle = identity::random16().map_err(|_| "FILE_NETWORK")?;
        let phase = if incoming {
            Phase::Incoming
        } else {
            Phase::Preparing
        };
        let report = FileTransfer {
            handle: handle.to_vec(),
            peer_node_id: crate::command::node_id_hex(&peer),
            incoming,
            name,
            phase: phase as i32,
            ..Default::default()
        };
        Ok(Self {
            peer,
            id,
            report,
            source: None,
            offer: None,
            deadline: now + WAIT_MS,
            progress: Arc::default(),
            task: None,
        })
    }
    fn start(&mut self, phase: Phase, now: u64, work: impl Future<Output = Work> + Send + 'static) {
        self.deadline = now + JOB_MS;
        self.report.phase = phase as i32;
        self.report.processed = 0;
        self.progress.bytes.store(0, Ordering::Relaxed);
        self.task = Some(tokio::spawn(work));
    }
}

struct FileOperation {
    id: u64,
    deadline: u64,
    write: bool,
    request: u64,
    out: crate::gui::Replies,
}

#[derive(Default)]
pub(super) struct Files {
    pub enabled: bool,
    pub clipboard_supported: bool,
    next_operation: u64,
    pending: Option<FileOperation>,
    peers: BTreeMap<NodeId, Peer>,
    active: Option<Active>,
    last: Option<FileTransfer>,
}

impl Files {
    pub fn report(&self) -> Option<FileTransfer> {
        self.active
            .as_ref()
            .map(|a| &a.report)
            .or(self.last.as_ref())
            .cloned()
    }
    pub fn clipboard_pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn expire_clipboard(&mut self, now: u64) {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| now >= p.deadline || p.out.is_closed())
        {
            self.end_clipboard(None);
        }
    }
    pub fn clipboard_result(&mut self, result: &ipc::FileClipboardResult, now: u64) {
        if let Some(p) = self.pending.as_ref().filter(|p| p.id == result.id) {
            self.end_clipboard(result.path.as_deref().filter(|_| now < p.deadline));
        }
    }
    pub fn end_clipboard(&mut self, path: Option<&str>) {
        use ipc::gui_frame::Msg;
        let Some(p) = self.pending.take() else {
            return;
        };
        let response = match path.filter(|_| self.enabled) {
            Some("") if p.write => Msg::OpResult(ipc::OpResult {
                ok: true,
                error_code: String::new(),
            }),
            Some(path) if !p.write && files::source_name(Path::new(path)).is_ok() => {
                Msg::FileSelection(ipc::FileSelection {
                    path: path.to_owned(),
                })
            }
            _ => Msg::OpResult(ipc::OpResult {
                ok: false,
                error_code: if p.write {
                    "FILE_COPY_FAILED"
                } else {
                    "FILE_NOT_COPIED"
                }
                .into(),
            }),
        };
        let _ = p.out.try_send((p.request, response));
    }
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub fn available(&self, peer: &NodeId) -> bool {
        self.peers
            .get(peer)
            .is_some_and(|p| p.link.peer_files_enabled())
    }
    pub fn publish(&self, caps: &mut Vec<i32>) {
        let cap = wire::Capability::FileTransfer as i32;
        if !self.enabled {
            caps.retain(|v| *v != cap);
        } else if !caps.contains(&cap) {
            caps.push(cap);
        }
    }
    pub fn link_up(&mut self, id: NodeId, remote: IpAddr, link: LinkHandle) {
        self.link_down(id);
        self.peers.insert(
            id,
            Peer {
                link,
                remote,
                next_offer: 0,
            },
        );
    }
    pub fn link_down(&mut self, id: NodeId) {
        self.peers.remove(&id);
        self.lost_permission(id);
    }
    pub fn lost_permission(&mut self, id: NodeId) {
        if self.active.as_ref().is_some_and(|a| a.peer == id) {
            self.cancel(Phase::Failed, "FILE_NETWORK", None);
        }
    }
    pub fn interrupt(&mut self) {
        self.end_clipboard(None);
        self.cancel(Phase::Cancelled, "", Some(FileStop::Cancelled));
    }
    pub fn disable(&mut self) {
        self.enabled = false;
        self.interrupt();
        self.last = None;
    }
    fn finish(&mut self, phase: Phase, error: &str, stop: Option<FileStop>) {
        let Some(mut a) = self.active.take() else {
            return;
        };
        if let Some(stop) = stop {
            let _ = self.send(a.peer, a.id, Body::Stop(stop as i32));
        }
        if self.enabled {
            a.report.phase = phase as i32;
            a.report.error_code = error.into();
            self.last = Some(std::mem::take(&mut a.report));
        }
    }
    fn cancel(&mut self, phase: Phase, error: &str, stop: Option<FileStop>) -> bool {
        let Some(a) = self.active.as_ref() else {
            return false;
        };
        let Some(unknown) = a.progress.cancel() else {
            return false;
        };
        if unknown {
            self.finish(Phase::Unknown, Issue::Unknown.code(), None);
        } else {
            self.finish(phase, error, stop);
        }
        true
    }
    fn send(&self, peer: NodeId, id: [u8; 16], body: Body) -> bool {
        self.peers.get(&peer).is_some_and(|p| {
            p.link
                .send_file_control(FileControl {
                    offer_id: id.to_vec(),
                    body: Some(body),
                })
                .is_ok()
        })
    }
}

impl Session {
    pub(crate) fn set_file_source(&mut self, enabled: bool) {
        self.files.enabled = enabled;
    }

    fn file_route(&self, peer: NodeId, id: [u8; 16], size: u64) -> Option<Route> {
        let p = self.files.peers.get(&peer)?;
        if !self.files.enabled || !self.trust.is_trusted(&peer) || !p.link.files_allowed() {
            return None;
        }
        let parent = p.link.auxiliary_secret()?;
        let binding = parent.binding();
        if binding.peer != peer
            || self.link_generations.get(&peer) != Some(&binding.generation)
            || self.layout_connections.get(&peer) != Some(&binding.connection_id)
        {
            return None;
        }
        Some(Route {
            parent,
            identity: self.identity.clone(),
            local: self.listen.ip(),
            peer: p.remote,
            id,
            size,
        })
    }

    pub(super) async fn file_clipboard(
        &mut self,
        request: u64,
        out: crate::gui::Replies,
        handle: Vec<u8>,
    ) {
        let fail = |code: &str| {
            let _ = out.try_send((
                request,
                ipc::gui_frame::Msg::OpResult(ipc::OpResult {
                    ok: false,
                    error_code: code.into(),
                }),
            ));
        };
        if !self.files.enabled || !self.files.clipboard_supported || request == 0 {
            return fail("FILE_UNAVAILABLE");
        }
        if self.files.busy() || self.files.clipboard_pending() {
            return fail("FILE_BUSY");
        }
        let write = !handle.is_empty();
        let write_path = if write {
            let Some(saved) = self.files.last.as_ref().filter(|t| {
                t.phase() == Phase::Saved
                    && t.incoming
                    && t.handle == handle
                    && protocol::files::valid_name(&t.name)
            }) else {
                return fail("FILE_STALE");
            };
            let path = self.paths.state_dir().join("received").join(&saved.name);
            let Ok(path) = path.into_os_string().into_string() else {
                return fail("FILE_NAME");
            };
            if files::source_name(Path::new(&path)).is_err() {
                return fail("FILE_NAME");
            }
            path
        } else {
            String::new()
        };
        self.files.next_operation = self.files.next_operation.wrapping_add(1).max(1);
        let id = self.files.next_operation;
        self.files.pending = Some(FileOperation {
            id,
            write,
            request,
            out,
            deadline: self.now_ms() + 2500,
        });
        if self
            .agent
            .send(super::Msg::FileClipboard(ipc::FileClipboard {
                id,
                write_path,
            }))
            .await
            .is_err()
        {
            self.files.end_clipboard(None);
        }
    }

    pub(super) fn offer_file(&mut self, request: ipc::SendFile) -> Result<(), &'static str> {
        if !self.files.enabled {
            return Err("FILES_OFF");
        }
        if self.files.busy() {
            return Err("FILE_BUSY");
        }
        let peer = NodeId::new(
            request
                .peer_node_id
                .as_slice()
                .try_into()
                .map_err(|_| "BAD_REQUEST")?,
        );
        let id = identity::random16().map_err(|_| "FILE_NETWORK")?;
        if self.file_route(peer, id, 0).is_none() {
            return Err("FILE_UNAVAILABLE");
        }
        let path = Path::new(&request.path);
        let name = files::source_name(path).map_err(Issue::code)?.to_owned();
        let now = self.now_ms();
        let mut a = Active::new(peer, id, name, false, now)?;
        a.start(
            Phase::Preparing,
            now,
            files::prepare(request.path.into(), a.progress.clone()),
        );
        self.files.last = None;
        self.files.active = Some(a);
        Ok(())
    }

    pub(super) fn file_decision(
        &mut self,
        decision: ipc::FileDecision,
    ) -> Result<(), &'static str> {
        if decision.choice() == FileChoice::Dismiss
            && self
                .files
                .last
                .as_ref()
                .is_some_and(|last| last.handle == decision.handle)
        {
            self.files.last = None;
            return Ok(());
        }
        let now = self.now_ms();
        let a = self
            .files
            .active
            .as_ref()
            .filter(|a| a.report.handle == decision.handle && now < a.deadline)
            .ok_or("FILE_STALE")?;
        let incoming = a.report.phase() == Phase::Incoming;
        match decision.choice() {
            FileChoice::Accept if incoming => {
                let route = self
                    .file_route(a.peer, a.id, a.report.size)
                    .ok_or("FILE_UNAVAILABLE")?;
                let a = self.files.active.as_mut().unwrap();
                let offer = a.offer.take().ok_or("FILE_STALE")?;
                a.start(
                    Phase::Opening,
                    now,
                    files::reserve(self.paths.state_dir().join("received"), offer, route),
                );
            }
            FileChoice::Decline if incoming => {
                self.files
                    .finish(Phase::Declined, "", Some(FileStop::Declined))
            }
            FileChoice::Cancel if !incoming => {
                if !self
                    .files
                    .cancel(Phase::Cancelled, "", Some(FileStop::Cancelled))
                {
                    return Err("FILE_STALE");
                }
            }
            _ => return Err("FILE_STALE"),
        }
        Ok(())
    }

    pub(super) fn file_control(&mut self, peer: NodeId, parent: [u8; 16], control: FileControl) {
        if !self.files.enabled || self.layout_connections.get(&peer) != Some(&parent) {
            return;
        }
        let Ok(id) = <[u8; 16]>::try_from(control.offer_id.as_slice()) else {
            return;
        };
        let now = self.now_ms();
        if let Some(Body::Offer(offer)) = control.body {
            let Some(p) = self.files.peers.get_mut(&peer) else {
                return;
            };
            if !p.link.files_allowed() {
                return;
            }
            let limited = now < p.next_offer;
            if !limited {
                p.next_offer = now + 2000;
            }
            if limited || self.files.busy() {
                if !self
                    .files
                    .active
                    .as_ref()
                    .is_some_and(|a| a.id == id && a.peer == peer)
                {
                    self.files.send(peer, id, Body::Stop(FileStop::Busy as i32));
                }
                return;
            }
            let Ok(mut a) = Active::new(peer, id, offer.name.clone(), true, now) else {
                return;
            };
            a.report.size = offer.size;
            a.offer = Some(offer);
            self.files.last = None;
            self.files.active = Some(a);
            return;
        }
        let Some(a) = self
            .files
            .active
            .as_ref()
            .filter(|a| a.peer == peer && a.id == id && now < a.deadline)
        else {
            return;
        };
        match control.body {
            Some(Body::Grant(grant)) if a.report.phase() == Phase::Offered => {
                let Some(route) = self.file_route(peer, id, a.report.size) else {
                    return;
                };
                let a = self.files.active.as_mut().unwrap();
                let Some(source) = a.source.take() else {
                    return;
                };
                a.start(
                    Phase::Sending,
                    now,
                    files::send(source, route, grant, a.progress.clone()),
                );
            }
            Some(Body::Stop(code)) => {
                let (phase, error) = match FileStop::try_from(code) {
                    Ok(FileStop::Declined) if a.report.phase() == Phase::Offered => {
                        (Phase::Declined, "")
                    }
                    Ok(FileStop::Cancelled) => (Phase::Cancelled, ""),
                    Ok(FileStop::Busy) => (Phase::Failed, "FILE_BUSY"),
                    Ok(FileStop::Exists) => (Phase::Failed, "FILE_PEER_EXISTS"),
                    Ok(FileStop::Limit) => (Phase::Failed, "FILE_PEER_LIMIT"),
                    Ok(FileStop::Changed) => (Phase::Failed, "FILE_CHANGED"),
                    _ => (Phase::Failed, "FILE_PEER_FAILED"),
                };
                self.files.cancel(phase, error, None);
            }
            _ => {}
        }
    }

    /// Check only a finished worker. Slow files, consent and TLS never own this loop.
    pub(super) async fn service_files(&mut self) {
        let now = self.now_ms();
        let Some(a) = self.files.active.as_mut() else {
            return;
        };
        if a.report.phase() == Phase::Preparing {
            a.report.size = a.progress.size.load(Ordering::Relaxed);
        }
        a.report.processed = a.progress.bytes.load(Ordering::Relaxed).min(a.report.size);
        if a.progress.waiting() {
            a.report.phase = Phase::Confirming as i32;
        }
        if !a.task.as_ref().is_some_and(|job| job.is_finished()) {
            if now >= a.deadline {
                self.files.cancel(
                    Phase::Failed,
                    Issue::Timeout.code(),
                    Some(FileStop::Cancelled),
                );
            }
            return;
        }
        let done = a.task.take().unwrap().await.unwrap_or(Err(Issue::Disk));
        match done {
            Ok(Completion::Sent) => self.files.finish(Phase::Sent, "", None),
            Ok(Completion::Saved) => self.files.finish(Phase::Saved, "", None),
            Err(Issue::Unknown) => self
                .files
                .finish(Phase::Unknown, Issue::Unknown.code(), None),
            Err(issue) => self
                .files
                .finish(Phase::Failed, issue.code(), Some(issue.stop())),
            Ok(Completion::Prepared(source)) => {
                let (peer, id) = (a.peer, a.id);
                a.report.size = source.offer.size;
                a.report.processed = 0;
                a.progress.bytes.store(0, Ordering::Relaxed);
                a.report.phase = Phase::Offered as i32;
                a.deadline = now + WAIT_MS;
                let offer = source.offer.clone();
                a.source = Some(source);
                if !self.files.send(peer, id, Body::Offer(offer)) {
                    self.files.finish(Phase::Failed, "FILE_NETWORK", None);
                }
            }
            Ok(Completion::Reserved(target)) => {
                let (peer, id) = (a.peer, a.id);
                if !self
                    .files
                    .send(peer, id, Body::Grant(target.listener.grant().clone()))
                {
                    self.files.finish(Phase::Failed, "FILE_NETWORK", None);
                    return;
                }
                let a = self.files.active.as_mut().unwrap();
                a.start(
                    Phase::Receiving,
                    now,
                    files::receive(*target, a.progress.clone()),
                );
            }
        }
    }
}
