//! Choosing a file never sends it. Keep the parent window alive until the
//! native dialog has answered, without stopping GUI IPC or the render loop.
use eframe::egui;
use std::{
    path::PathBuf,
    sync::{mpsc, Arc},
};
use ui_text::Key;
use winit::{raw_window_handle::HasWindowHandle, window::Window};

pub(crate) type Selection = Result<Option<PathBuf>, Key>;

#[derive(Default)]
pub(crate) struct Picker(Option<mpsc::Receiver<Selection>>);
impl Picker {
    pub fn start(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        title: &'static str,
    ) -> Result<(), Key> {
        if self.0.is_some() {
            return Err(Key::FilePicking);
        }
        let parent = frame
            .winit_window()
            .cloned()
            .ok_or(Key::PickerUnavailable)?;
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("bifrost-file-picker".into())
            .spawn(move || {
                let answer = choose(parent, title);
                let _ = tx.send(answer);
                ctx.request_repaint();
            })
            .map_err(|_| Key::PickerUnavailable)?;
        self.0 = Some(rx);
        Ok(())
    }

    pub fn poll(&mut self) -> Option<Selection> {
        let result = match self.0.as_ref()?.try_recv() {
            Ok(value) => value,
            Err(mpsc::TryRecvError::Disconnected) => Err(Key::PickerUnavailable),
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        self.0 = None;
        Some(result)
    }
}

pub(crate) fn open_folder(vm: &mut crate::view_model::ViewModel) {
    let path = vm.config.state_dir.join("received");
    let opener = if cfg!(windows) {
        "explorer.exe"
    } else {
        "xdg-open"
    };
    if path.is_absolute()
        && path
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && !m.is_symlink())
    {
        if let Ok(mut child) = std::process::Command::new(opener).arg(&path).spawn() {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return;
        }
    }
    vm.set_outcome(crate::view_model::Outcome::failed(ui_text::text(
        vm.look.language,
        Key::InboxUnavailable,
    )));
}

#[cfg(windows)]
fn choose(parent: Arc<Window>, title: &str) -> Selection {
    use winit::raw_window_handle::RawWindowHandle;
    let RawWindowHandle::Win32(handle) = parent
        .window_handle()
        .map_err(|_| Key::PickerUnavailable)?
        .as_raw()
    else {
        return Err(Key::PickerUnavailable);
    };
    bifrost_desktop::choose_file(handle.hwnd, title).map_err(|_| Key::PickerUnavailable)
}

#[cfg(target_os = "linux")]
fn choose(parent: Arc<Window>, title: &str) -> Selection {
    use ashpd::desktop::{file_chooser::SelectedFiles, ResponseError};
    use winit::raw_window_handle::HasDisplayHandle;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Key::PickerUnavailable)?;
    runtime.block_on(async {
        let window = parent.window_handle().map_err(|_| Key::PickerUnavailable)?;
        let display = parent
            .display_handle()
            .map_err(|_| Key::PickerUnavailable)?;
        let id =
            ashpd::WindowIdentifier::from_raw_handle(&window.as_raw(), Some(&display.as_raw()))
                .await;
        let conn = ashpd::zbus::Connection::session()
            .await
            .map_err(|_| Key::PickerUnavailable)?;
        let result = SelectedFiles::open_file()
            .connection(Some(conn))
            .title(title)
            .identifier(id)
            .multiple(false)
            .directory(false)
            .modal(true)
            .send()
            .await
            .and_then(|r| r.response());
        match result {
            Ok(files) => {
                let [uri] = files.uris() else {
                    return Err(Key::FileOneOnly);
                };
                let url = url::Url::parse(uri.as_str()).map_err(|_| Key::FileNameRejected)?;
                if url.query().is_some() || url.fragment().is_some() {
                    return Err(Key::FileNameRejected);
                }
                url.to_file_path()
                    .map(Some)
                    .map_err(|_| Key::FileNameRejected)
            }
            Err(ashpd::Error::Response(ResponseError::Cancelled)) => Ok(None),
            Err(_) => Err(Key::PickerUnavailable),
        }
    })
}
