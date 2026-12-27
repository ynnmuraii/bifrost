//! Local OS file references are not clipboard payloads. A request produces
//! exactly one path for review, or confirms a native copy of a saved file.
use super::Backend;
use std::{future::Future, pin::Pin};

pub(crate) type FileJob = Pin<Box<dyn Future<Output = Option<String>> + Send>>;

impl Backend {
    pub(crate) fn file_clipboard_available(&self) -> bool {
        match self {
            Self::Dry(_) => false,
            #[cfg(windows)]
            Self::Win(w) => w.clipboard_available(),
            #[cfg(target_os = "linux")]
            Self::X11(x) => x.clipboard.is_some(),
            #[cfg(target_os = "linux")]
            Self::Wayland(w) => w.clipboard.is_some(),
        }
    }

    pub(crate) fn file_clipboard(&self, write_path: String) -> Option<FileJob> {
        if !self.file_clipboard_available()
            || write_path.len() > 4096
            || (!write_path.is_empty() && !std::path::Path::new(&write_path).is_absolute())
        {
            return None;
        }
        match self {
            Self::Dry(_) => None,
            #[cfg(windows)]
            Self::Win(_) => Some(Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    if write_path.is_empty() {
                        platform_win::clipboard::read_file().ok()
                    } else {
                        platform_win::clipboard::write_file(&write_path)
                            .ok()
                            .map(|()| String::new())
                    }
                })
                .await
                .ok()?
            })),
            #[cfg(target_os = "linux")]
            Self::X11(x) => {
                let actor = x.clipboard.as_ref()?;
                if write_path.is_empty() {
                    let reply = actor.begin_read_file().ok()?;
                    Some(Box::pin(async move {
                        tokio::task::spawn_blocking(move || reply.recv().ok().flatten())
                            .await
                            .ok()?
                    }))
                } else {
                    let reply = actor.begin_set_file(&write_path).ok()?;
                    Some(Box::pin(async move {
                        tokio::task::spawn_blocking(move || {
                            reply.recv().ok()?.ok().map(|()| String::new())
                        })
                        .await
                        .ok()?
                    }))
                }
            }
            #[cfg(target_os = "linux")]
            Self::Wayland(w) => {
                let actor = w.clipboard.as_ref()?;
                if write_path.is_empty() {
                    let reply = actor.begin_read_file();
                    Some(Box::pin(async move { reply.await.ok()? }))
                } else {
                    let reply = actor.begin_set_file(&write_path)?;
                    Some(Box::pin(async move {
                        reply.await.ok()?.ok().map(|()| String::new())
                    }))
                }
            }
        }
    }
}
