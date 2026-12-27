//! Desktop notifications are optional. A missing or stalled daemon must not
//! block the tray menu, IPC or shutdown. Keep a single native prompt at most.
use crate::{alerts::Alert, language_of, menu::Action, State};
use futures_util::StreamExt;
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep, timeout},
};
use ui_text::{text, Key, Lang};
use zbus::{zvariant::Value, Connection, Proxy};

const SERVICE: &str = "org.freedesktop.Notifications";
const LIFETIME: Duration = Duration::from_secs(12);

pub(super) async fn run(
    mut state: watch::Receiver<State>,
    commands: mpsc::UnboundedSender<Action>,
) {
    let mut last = None;
    loop {
        let (alert, lang) = match state
            .wait_for(|s| s.alert.is_some() && s.alert != last)
            .await
        {
            Ok(s) => (
                s.alert.expect("matched alert"),
                language_of(s.look_file.as_deref()),
            ),
            Err(_) => return,
        };
        last = Some(alert);
        let _ = timeout(
            LIFETIME + Duration::from_secs(2),
            show(&mut state, &commands, alert, lang),
        )
        .await;
    }
}

async fn show(
    state: &mut watch::Receiver<State>,
    commands: &mpsc::UnboundedSender<Action>,
    alert: Alert,
    lang: Lang,
) -> zbus::Result<()> {
    let bus = Connection::session().await?;
    let proxy = Proxy::new(&bus, SERVICE, "/org/freedesktop/Notifications", SERVICE).await?;
    let mut clicked = proxy.receive_signal("ActionInvoked").await?;
    if state.borrow().alert != Some(alert) {
        return Ok(());
    }
    let hints = HashMap::from([
        ("transient", Value::Bool(true)),
        ("suppress-sound", Value::Bool(true)),
    ]);
    let actions = ["default", text(lang, Key::OpenBifrost)];
    let id: u32 = proxy
        .call(
            "Notify",
            &(
                "Bifrost",
                0u32,
                "",
                "Bifrost",
                text(lang, alert.text),
                actions.as_slice(),
                hints,
                LIFETIME.as_millis() as i32,
            ),
        )
        .await?;
    let until = sleep(LIFETIME);
    tokio::pin!(until);
    loop {
        let signal = tokio::select! {
            biased;
            _ = state.wait_for(|s| s.alert != Some(alert)) => break,
            _ = &mut until => break,
            signal = clicked.next() => signal,
        };
        let Some(signal) = signal else { break };
        if matches!(signal.body().deserialize::<(u32,&str)>(),Ok((n,"default")) if n==id) {
            if state.borrow().alert == Some(alert) {
                let _ = commands.send(Action::Open);
            }
            break;
        }
    }
    proxy.call_noreply("CloseNotification", &(id,)).await
}
