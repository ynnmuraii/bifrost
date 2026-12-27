//! Live session state, a separate local check, and explicit report export.

use eframe::egui;
use ui_text::{fill, text, Key};

use super::act;
use super::modal::row;
use super::theme::{fam, Palette};
use super::widgets::{self, Kind};
use crate::view_model::diagnostics::{Report, Scan, Status};
use crate::view_model::{Action, Modal, Request, Side, ViewModel};
use bifrost_desktop::workspace::Remedy;

pub(super) fn body(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    timing: &mut Option<super::timing::Timing>,
    actions: &mut Vec<Action>,
) {
    let lang = vm.look.language;
    row(ui, pal, text(lang, Key::State2), false, |ui| {
        if let Some(workspace) = vm.workspace().filter(|_| vm.connection.is_connected()) {
            let quality = workspace
                .link_quality()
                .map_or_else(|| vm.link_line(), |key| text(lang, key));
            widgets::wrapped(ui, quality, 15.0, fam::sans_semibold(), pal.ink);
            workspace.advice(lang, |line, remedy| {
                widgets::wrapped(ui, line, 14.0, fam::sans(), pal.ink);
                if let Some(remedy) = remedy {
                    offer(ui, pal, vm, remedy, actions);
                }
            });
            if workspace.peers().any(|peer| peer.online) {
                route_help(ui, pal, vm, actions);
            }
        } else {
            widgets::wrapped(
                ui,
                text(lang, Key::NoDataFromTheService),
                14.0,
                fam::sans(),
                pal.ink,
            );
        }
        let busy = vm.settings.scan == Scan::Running;
        act(
            ui,
            pal,
            text(
                lang,
                if busy {
                    Key::ScanBusy
                } else {
                    Key::CheckComputer
                },
            ),
            Kind::Solid,
            !busy,
            actions,
            || Action::Diagnose,
        );
        match &vm.settings.scan {
            Scan::Unavailable => {
                widgets::wrapped(
                    ui,
                    text(lang, Key::ScanNotReady),
                    13.0,
                    fam::sans(),
                    pal.accent_ink,
                );
            }
            Scan::Running | Scan::Ready(_) => {}
            Scan::Idle => {
                widgets::hint(ui, pal, text(lang, Key::ScanHelp));
            }
        }
    });
    let latest = match &vm.settings.scan {
        Scan::Ready(report) if report.current_language(lang) => Some(report.as_ref()),
        _ => None,
    };
    if let Some(report) = latest {
        row(ui, pal, text(lang, Key::LastScan), false, |ui| {
            let passed = report
                .checks
                .iter()
                .filter(|c| c.status == Status::Pass)
                .count();
            let skipped = report
                .checks
                .iter()
                .filter(|c| c.status == Status::Skipped)
                .count();
            let attention = report.checks.len() - passed - skipped;
            widgets::wrapped(
                ui,
                &fill(lang, Key::ScanCount, &[&passed, &skipped, &attention]),
                14.0,
                fam::sans_semibold(),
                pal.ink,
            );
            for check in report.checks.iter().take(attention) {
                ui.separator();
                let title = format!("{} · {}", check.title, text(lang, check.status.label()));
                widgets::wrapped(ui, &title, 14.0, fam::sans_semibold(), pal.accent_ink);
                widgets::wrapped(
                    ui,
                    text(lang, check.suggestion()),
                    13.0,
                    fam::sans(),
                    pal.ink,
                );
            }
        });
    }
    if vm.connection.is_connected() && vm.gui_has(protocol::ipc::GuiFeature::Workday) {
        row(ui, pal, text(lang, Key::WorkdayTitle), false, |ui| {
            workday(ui, pal, vm, actions);
        });
    }
    row(ui, pal, text(lang, Key::Details), false, |ui| {
        ui.collapsing(text(lang, Key::ScanDetails), |ui| {
            details(ui, pal, vm, latest)
        });
        super::timing::show(ui, pal, lang, timing);
    });
    row(ui, pal, text(lang, Key::Report), true, |ui| {
        act(
            ui,
            pal,
            text(lang, Key::SaveTheDiagnostics2),
            Kind::Plain,
            vm.connection.is_connected() && !vm.silent,
            actions,
            || Action::ExportDiagnostics(String::new()),
        );
        if let Some(outcome) = &vm.settings.export {
            widgets::wrapped(ui, &outcome.line(lang), 13.0, fam::sans(), pal.ink);
        } else {
            widgets::hint(ui, pal, text(lang, Key::NoReportHasBeenSavedYet));
        }
        widgets::hint(
            ui,
            pal,
            text(
                lang,
                Key::TheServiceWritesTheReportWithoutKeysAndWithoutTheClipboard,
            ),
        );
    });
}

fn workday(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    use protocol::ipc::{EditWorkday, WorkdayAction as Edit};
    let Some(ws) = vm.workspace() else { return };
    let lang = vm.look.language;
    let enabled = !vm.silent && !vm.inflight.iter().any(|r| r.request == Request::Workday);
    let edit = |action: Edit| {
        Action::Workday(EditWorkday {
            revision: ws.0.workday.as_ref().map_or(0, |report| report.revision),
            action: action as i32,
        })
    };
    let Some(run) = &ws.0.workday else {
        widgets::hint(ui, pal, text(lang, Key::WorkdayHelp));
        act(
            ui,
            pal,
            text(lang, Key::WorkdayBegin),
            Kind::Plain,
            enabled,
            actions,
            || edit(Edit::Start),
        );
        return;
    };
    let state = if run.running {
        Key::WorkdayLive
    } else {
        Key::WorkdayFinished
    };
    widgets::wrapped(
        ui,
        &fill(lang, state, &[&run.minutes]),
        15.,
        fam::sans_semibold(),
        pal.ink,
    );
    widgets::wrapped(
        ui,
        &fill(lang, Key::WorkdayTotal, &[&run.crossings]),
        14.,
        fam::sans(),
        pal.ink,
    );
    for (count, label, mark, undo, undo_label, key, can_mark) in [
        (
            run.unwanted,
            Key::WorkdayUnwanted,
            Edit::Unwanted,
            Edit::UndoUnwanted,
            Key::WorkdayUndoCrossing,
            Key::WorkdayMark,
            ws.can_mark_crossing().is_some(),
        ),
        (
            run.stuck,
            Key::WorkdayStuck,
            Edit::Stuck,
            Edit::UndoStuck,
            Key::WorkdayUndoStuck,
            Key::WorkdayMarkStuck,
            run.stuck < u32::MAX,
        ),
    ] {
        widgets::duo(ui, |ui| {
            let ink = if count == 0 { pal.ink } else { pal.accent_ink };
            widgets::text(
                ui,
                &fill(lang, label, &[&count]),
                14.,
                fam::sans_medium(),
                ink,
            );
            if !run.running {
                return;
            }
            if widgets::notice_button(ui, pal, text(lang, key), Kind::Plain, enabled && can_mark)
                .clicked()
            {
                actions.push(edit(mark));
            }
            if count > 0 {
                let undo_button =
                    widgets::small_button(ui, pal, text(lang, Key::WorkdayUndo), enabled);
                ui.ctx().accesskit_node_builder(undo_button.id, |node| {
                    node.set_label(text(lang, undo_label))
                });
                if undo_button.clicked() {
                    actions.push(edit(undo));
                }
            }
        });
    }
    let (label, action) = if run.running {
        widgets::hint(ui, pal, text(lang, Key::WorkdayNote));
        (Key::WorkdayFinish, Edit::Finish)
    } else {
        (Key::WorkdayClear, Edit::Clear)
    };
    act(
        ui,
        pal,
        text(lang, label),
        Kind::Plain,
        enabled,
        actions,
        || edit(action),
    );
}

fn offer(
    ui: &mut egui::Ui,
    pal: &Palette,
    vm: &ViewModel,
    remedy: Remedy,
    actions: &mut Vec<Action>,
) {
    let (label, action, pending) = match remedy {
        Remedy::Claim => (Key::ClaimInput, Action::Claim, Some(Request::Claim)),
        Remedy::RetryInput => (
            Key::StartAgain,
            Action::RetryAgent,
            Some(Request::RetryAgent),
        ),
        Remedy::Resume => (
            Key::ResumeCrossings,
            Action::PauseEdges(0),
            Some(Request::PauseEdges),
        ),
        Remedy::Settings => (Key::Settings, Action::ToggleModal(Modal::Settings), None),
        Remedy::Keys => (Key::Change, Action::ToggleModal(Modal::Keys), None),
        Remedy::Clipboard => (Key::Clipboard, Action::ToggleModal(Modal::Clip), None),
        Remedy::Pairs => (Key::Pairs, Action::ToggleModal(Modal::Pairs), None),
    };
    let enabled = !vm.inflight.iter().any(|p| Some(p.request) == pending);
    if widgets::small_button(ui, pal, text(vm.look.language, label), enabled).clicked() {
        actions.push(action);
    }
}

fn route_help(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, actions: &mut Vec<Action>) {
    let e = &vm.editor;
    let lang = vm.look.language;
    if e.nodes.len() < 2
        || e.dirty()
        || e.save.sent.is_some()
        || e.links.iter().any(|link| link.active && !link.disabled)
    {
        return;
    }
    if e.links.is_empty() {
        if let Some((_, there)) = vm.simple_pair() {
            let node = &e.nodes[there];
            widgets::wrapped(ui, text(lang, Key::AdviceNoLink), 14., fam::sans(), pal.ink);
            ui.collapsing(text(lang, Key::AlignTransition), |ui| {
                widgets::hint(ui, pal, &fill(lang, Key::AdviceSide, &[&node.label(lang)]));
                ui.horizontal_wrapped(|ui| {
                    for side in Side::ALL {
                        if widgets::small_button(ui, pal, side.label(lang), true).clicked() {
                            actions.push(Action::PlacePeer {
                                node_id: node.node_id.clone(),
                                side,
                            });
                            actions.push(Action::CloseModal);
                        }
                    }
                });
            });
            return;
        }
    }
    let key = if e.links.is_empty() {
        Key::AdviceNoRoute
    } else if e.links.iter().any(|l| l.disabled) {
        Key::AdviceEnableBridge
    } else {
        Key::AdviceWaitForScreen
    };
    widgets::wrapped(ui, text(lang, key), 14., fam::sans(), pal.ink);
    if widgets::small_button(ui, pal, text(lang, Key::AdviceMap), true).clicked() {
        actions.push(Action::CloseModal);
    }
}

fn details(ui: &mut egui::Ui, pal: &Palette, vm: &ViewModel, report: Option<&Report>) {
    let lang = vm.look.language;
    if vm.connection.is_connected() && !vm.silent {
        widgets::wrapped(
            ui,
            &fill(lang, Key::Link, &[&vm.link_line()]),
            13.0,
            fam::sans(),
            pal.ink,
        );
        if let Some(delay) = vm.delay_line() {
            widgets::hint(ui, pal, &delay);
        }
        if let Some(reason) = vm.agent_degraded_reason() {
            widgets::hint(ui, pal, reason);
        }
        for line in vm.limits().into_iter().chain(vm.inactive_link_lines()) {
            widgets::hint(ui, pal, &line);
        }
        if let Some(status) = &vm.status {
            if !status.transition_disabled_reason.is_empty() {
                widgets::hint(ui, pal, &status.transition_disabled_reason);
            }
        }
    } else if let Some(reason) = vm.disconnected_reason() {
        widgets::hint(ui, pal, reason);
    }
    let dir = &vm.config.state_dir;
    widgets::text(
        ui,
        text(lang, Key::Directory),
        13.,
        fam::sans_semibold(),
        pal.ink,
    );
    if dir.as_os_str().is_empty() {
        widgets::hint(ui, pal, text(lang, Key::TheServiceSStateDirectoryIsUnknown));
    } else {
        widgets::wrapped(ui, &dir.to_string_lossy(), 12., fam::mono(), pal.ink2);
    }
    if let Some(report) = report {
        for check in &report.checks {
            ui.separator();
            let title = format!("{} · {}", check.title, text(lang, check.status.label()));
            widgets::wrapped(ui, &title, 13., fam::sans_semibold(), pal.ink);
            widgets::hint(ui, pal, &check.detail);
        }
    }
}
