//! A picker or a native drop stages a file for review. Only the Send button
//! creates an offer. The peer id, not a mutable display name, owns the selection.
use super::{node_id_bytes, Modal, Msg, Outcome, Request, ViewModel};
use protocol::ipc::{self, FileChoice};
use std::path::{Path, PathBuf};
use ui_text::{text, Key};

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub peer: Option<String>,
    pub path: String,
    pub picking: bool,
    pub reading: bool,
    pub manual: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Review {
        target: Option<String>,
        file: Option<PathBuf>,
    },
    InvalidDrop,
    Target(String),
    Choose,
    Manual,
    Path(String),
    OpenFolder,
    FromClipboard,
    CopyReceived(Vec<u8>),
    Drag(Vec<u8>),
    Enable(bool),
    Send {
        peer: String,
        path: String,
    },
    Decide {
        handle: Vec<u8>,
        choice: FileChoice,
    },
}
impl Edit {
    pub(super) fn wire(&self) -> Option<(Request, Msg)> {
        match self {
            Self::FromClipboard => {
                return Some((
                    Request::ReadFile,
                    Msg::FileClipboardRequest(ipc::FileClipboardRequest::default()),
                ))
            }
            Self::CopyReceived(id) => {
                return Some((
                    Request::CopyFile,
                    Msg::FileClipboardRequest(ipc::FileClipboardRequest {
                        saved_handle: id.clone(),
                    }),
                ))
            }
            _ => {}
        }
        Some((
            Request::Files,
            match self {
                Self::Enable(enabled) => Msg::SetFiles(ipc::SetFiles { enabled: *enabled }),
                Self::Send { peer, path } => Msg::SendFile(ipc::SendFile {
                    peer_node_id: node_id_bytes(peer),
                    path: path.clone(),
                }),
                Self::Decide { handle, choice } => Msg::FileDecision(ipc::FileDecision {
                    handle: handle.clone(),
                    choice: *choice as i32,
                }),
                _ => return None,
            },
        ))
    }
}

impl Draft {
    pub fn name(&self) -> Option<&str> {
        let path = Path::new(&self.path);
        if !path.is_absolute() || self.path.len() > 4096 || self.path.contains('\0') {
            return None;
        }
        path.file_name()?
            .to_str()
            .filter(|name| protocol::files::valid_name(name))
    }
}

impl ViewModel {
    pub fn file_pending(&self) -> bool {
        self.inflight.iter().any(|r| {
            matches!(
                r.request,
                Request::Files | Request::ReadFile | Request::CopyFile
            )
        })
    }

    pub(super) fn edit_files(&mut self, edit: &Edit) {
        self.outcome = None;
        let draft = &mut self.settings.files;
        match edit {
            Edit::Review { target, file } => {
                *draft = Draft {
                    peer: target.clone(),
                    ..Default::default()
                };
                self.modal = Some(Modal::Files);
                self.appearance_open = false;
                if let Some(path) = file {
                    self.file_selected(path.clone());
                }
            }
            Edit::InvalidDrop => {
                *draft = Draft::default();
                self.modal = Some(Modal::Files);
                self.set_outcome(Outcome::failed(text(self.look.language, Key::FileOneOnly)));
            }
            Edit::Target(id) => draft.peer = Some(id.clone()),
            Edit::Choose => draft.picking = true,
            Edit::FromClipboard => {
                draft.reading = true;
                draft.path.clear();
            }
            Edit::Manual => draft.manual = !draft.manual,
            Edit::Path(path) => draft.path.clone_from(path),
            Edit::Enable(false) => *draft = Draft::default(),
            _ => {}
        }
    }
    fn file_selected(&mut self, path: PathBuf) {
        let draft = &mut self.settings.files;
        draft.path = path.into_os_string().into_string().unwrap_or_default();
        draft.manual = false;
        if draft.name().is_none() {
            draft.path.clear();
            self.set_outcome(Outcome::failed(text(
                self.look.language,
                Key::FileNameRejected,
            )));
        }
    }
    pub(super) fn selected_clipboard_file(&mut self, id: u64, path: String) {
        if self
            .inflight
            .iter()
            .any(|r| r.id == id && r.request == Request::ReadFile)
        {
            self.take_inflight(id);
            if std::mem::take(&mut self.settings.files.reading)
                && self.modal == Some(Modal::Files)
                && self
                    .status
                    .as_ref()
                    .is_some_and(|s| s.files_enabled && s.file_clipboard)
            {
                self.file_selected(path.into());
            }
        }
    }

    pub(crate) fn file_picker_returned(&mut self, answer: crate::file_picker::Selection) {
        let was_open = std::mem::take(&mut self.settings.files.picking);
        if !was_open
            || self.modal != Some(Modal::Files)
            || self.silent
            || !self.connection.is_connected()
        {
            return;
        }
        match answer {
            Ok(Some(file)) => self.file_selected(file),
            Ok(None) => {}
            Err(key) => {
                self.settings.files.manual = true;
                self.set_outcome(Outcome::failed(text(self.look.language, key)));
            }
        }
    }
    pub(super) fn fold_transfer(&mut self, status: &ipc::Status) {
        let old = self.status.as_ref().and_then(|s| s.file_transfer.as_ref());
        if !status.files_enabled && self.status.as_ref().is_some_and(|s| s.files_enabled) {
            self.settings.files = Draft::default();
        }
        if status
            .file_transfer
            .as_ref()
            .is_some_and(|t| old.is_none_or(|o| o.handle != t.handle))
        {
            self.settings.files = Draft::default();
            if bifrost_desktop::workspace::Workspace(status)
                .incoming_file()
                .is_some()
                && self.modal.is_none()
                && !self.appearance_open
                && !self.pairing.expanded
            {
                // No OS focus request. Don't interrupt an existing dialog or pairing.
                self.modal = Some(Modal::Files);
                self.outcome = None;
            }
        }
        if self
            .settings
            .files
            .peer
            .as_deref()
            .is_some_and(|id| !status.members.iter().any(|p| p.node_id == id))
        {
            self.settings.files.peer = None;
        }
    }
}

pub(crate) fn issue(code: &str) -> Key {
    match code {
        "FILES_OFF" => Key::FilesOff,
        "FILE_NOT_COPIED" => Key::FileNotCopied,
        "FILE_COPY_FAILED" => Key::FileCopyFailed,
        "FILE_NAME" => Key::FileNameRejected,
        "FILE_SOURCE" => Key::FileSourceFailed,
        "FILE_CHANGED" => Key::FileChanged,
        "FILE_LIMIT" => Key::FileLimit,
        "FILE_DISK" => Key::FileDisk,
        "FILE_EXISTS" => Key::FileExists,
        "FILE_PEER_EXISTS" => Key::FilePeerExists,
        "FILE_PEER_LIMIT" => Key::FilePeerLimit,
        "FILE_PEER_FAILED" => Key::FilePeerFailed,
        "FILE_UNKNOWN" => Key::FileUnknown,
        "FILE_STALE" => Key::FileStale,
        "FILE_TIMEOUT" => Key::FileTimeout,
        "FILE_BUSY" => Key::FileBusy,
        "FILE_UNAVAILABLE" => Key::FileUnavailable,
        "FILE_CANCELLED" => Key::FileCancelled,
        "CONFIG_SAVE_FAILED" | "SETTINGS_BUSY" => Key::FileSettingsFailed,
        _ => Key::FileNetwork,
    }
}
