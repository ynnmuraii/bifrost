//! A transfer never carries a button hold across computers. The second drag
//! starts from an already saved file, on the receiving computer's desktop.
use crate::view_model::{Modal, Outcome, ViewModel};
use protocol::ipc::FilePhase;
use std::path::PathBuf;
use ui_text::{text, Key};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

fn path(vm: &ViewModel, handle: &[u8]) -> Option<PathBuf> {
    let status = vm.status.as_ref()?;
    let transfer = status.file_transfer.as_ref()?;
    if vm.silent
        || !vm.connection.is_connected()
        || vm.modal != Some(Modal::Files)
        || !status.files_enabled
        || !transfer.incoming
        || transfer.phase() != FilePhase::Saved
        || transfer.handle != handle
        || handle.len() != 16
        || !protocol::files::valid_name(&transfer.name)
    {
        return None;
    }
    let path = vm.config.state_dir.join("received").join(&transfer.name);
    let meta = path.symlink_metadata().ok()?;
    if !path.is_absolute() || !meta.is_file() || meta.len() != transfer.size {
        return None;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return None;
        }
    }
    Some(path)
}

#[derive(Default)]
pub(crate) struct Drag {
    #[cfg(target_os = "linux")]
    active: Option<Pending>,
}

#[cfg(target_os = "linux")]
struct Pending {
    handle: Vec<u8>,
    _stop: std::sync::mpsc::Sender<()>,
    result: std::sync::mpsc::Receiver<bool>,
}

fn refused(vm: &mut ViewModel) {
    vm.set_outcome(Outcome::info(text(
        vm.look.language,
        Key::DragFileCancelled,
    )));
}

impl Drag {
    pub fn start(
        &mut self,
        frame: &eframe::Frame,
        ctx: &eframe::egui::Context,
        vm: &mut ViewModel,
        handle: Vec<u8>,
    ) {
        let Some(file) = path(vm, &handle) else {
            return refused(vm);
        };
        let Ok(window) = frame.window_handle() else {
            return refused(vm);
        };
        #[cfg(windows)]
        {
            let _ = ctx;
            if let RawWindowHandle::Win32(w) = window.as_raw() {
                if platform_win::file_drag::copy(w.hwnd, &file).unwrap_or(false) {
                    return;
                }
            }
            refused(vm);
        }
        #[cfg(target_os = "linux")]
        {
            let parent = match window.as_raw() {
                RawWindowHandle::Xlib(w) => w.window as u32,
                RawWindowHandle::Xcb(w) => w.window.get(),
                _ => return refused(vm),
            };
            if self.active.is_some() {
                return;
            }
            let (stop, cancel) = std::sync::mpsc::channel();
            let (tx, result) = std::sync::mpsc::channel();
            let repaint = ctx.clone();
            if std::thread::Builder::new()
                .name("bifrost-file-drag".into())
                .spawn(move || {
                    let copied = file.to_str().is_some_and(|s| {
                        platform_x11::file_drag::copy(s, parent, &cancel).unwrap_or(false)
                    });
                    let _ = tx.send(copied);
                    repaint.request_repaint();
                })
                .is_err()
            {
                return refused(vm);
            }
            self.active = Some(Pending {
                handle,
                _stop: stop,
                result,
            });
        }
    }

    #[cfg(target_os = "linux")]
    pub fn poll(&mut self, vm: &mut ViewModel) {
        let Some(job) = &self.active else {
            return;
        };
        if vm.modal != Some(Modal::Files)
            || vm.silent
            || !vm.status.as_ref().is_some_and(|s| {
                s.files_enabled
                    && s.file_transfer
                        .as_ref()
                        .is_some_and(|t| t.handle == job.handle)
            })
        {
            self.active = None;
            return;
        }
        match job.result.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Ok(true) => {}
            _ => refused(vm),
        }
        self.active = None;
    }
}
