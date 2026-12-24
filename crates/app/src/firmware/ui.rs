//! Firmware flashing tool window for the `--preview` application.
//!
//! A single window hosts two pages (tabs) matching the Openterface_QT
//! firmware tooling:
//!
//! - **WCH Control Chip**: scan / connect a WCH USB ISP bootloader device,
//!   show chip information, pick a `.hex`/`.bin` image and flash, verify and
//!   reset it.
//! - **MS Video Chip**: show the current firmware version, check the remote
//!   firmware index, update from the network, back up the EEPROM to a `.bin`
//!   file and write a local `.bin` image (EEPROM for MS2109/MS2109S, SPI
//!   flash for MS2130S).
//!
//! All device and network work runs on background threads; the UI receives
//! progress through channels and never blocks a repaint. The MS chip
//! operations ask the preview app to suspend the host KVM session before the
//! worker opens its own HID handle and to resume it afterwards.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

use eframe::egui;
use openterface_kvm_essential_core::{DeviceInfo, VideoChipKind};

use crate::i18n::Catalog;
use crate::preview_theme::{self, palette};

use super::ms::{self, FlashOutcome, HidSessionTransport, MsHidTransport, MsStage, MsTiming};
use super::net::{self, NetError, NetErrorKind, RemoteFirmware, VersionComparison};
use super::wch::{self, WchChipReport, WchScanEntry, WchStage, WchUsbTransport};

const WINDOW_WIDTH: f32 = 620.0;

/// Device state passed from the preview application every frame.
#[derive(Clone)]
pub struct FirmwareDeviceInfo {
    pub chip: VideoChipKind,
    pub chip_label: Option<String>,
    pub current_version: Option<String>,
    pub device: Option<DeviceInfo>,
}

/// Requests the preview app acts on after drawing the firmware UI.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareUiEffects {
    /// The host KVM session must be torn down before the pending MS
    /// operation starts.
    pub suspend_host: bool,
    /// The host KVM session may be restarted because the MS operation ended.
    pub resume_host: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FirmwareTab {
    Wch,
    Ms,
}

/// Persistent state of the firmware flashing tool window.
pub struct FirmwareUi {
    open: bool,
    tab: FirmwareTab,
    wch: WchPage,
    ms: MsPage,
    dialog: Option<Dialog>,
    file_dialog: Option<FileDialog>,
    last_rect: Option<egui::Rect>,
    created: Instant,
    last_dir: Option<PathBuf>,
}

impl Default for FirmwareUi {
    fn default() -> Self {
        let (wch_tx, wch_rx) = channel();
        let (ms_tx, ms_rx) = channel();
        Self {
            open: false,
            tab: FirmwareTab::Wch,
            wch: WchPage::new(wch_tx, wch_rx),
            ms: MsPage::new(ms_tx, ms_rx),
            dialog: None,
            file_dialog: None,
            last_rect: None,
            created: Instant::now(),
            last_dir: None,
        }
    }
}

impl FirmwareUi {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        if !self.open {
            self.dialog = None;
            self.file_dialog = None;
        }
    }

    /// Open the tool directly on the WCH page (headless screenshot tests).
    #[cfg(test)]
    pub(crate) fn open_wch_for_test(&mut self) {
        self.open = true;
        self.tab = FirmwareTab::Wch;
    }

    /// Open the tool directly on the MS page without triggering the remote
    /// version check (headless screenshot tests).
    #[cfg(test)]
    pub(crate) fn open_ms_for_test(&mut self, info: &FirmwareDeviceInfo) {
        self.open = true;
        self.tab = FirmwareTab::Ms;
        self.ms.refresh_info(info);
        self.ms.auto_checked = true;
    }

    /// `true` while the pointer is over the tool window (used to keep target
    /// input from receiving clicks on the window chrome).
    pub fn pointer_over_window(&self, pos: egui::Pos2) -> bool {
        self.last_rect.is_some_and(|rect| rect.contains(pos))
    }

    /// Cancel background work and release worker channels (application exit).
    pub fn shutdown(&mut self) {
        self.wch.cancel.store(true, Ordering::Relaxed);
        self.ms.cancel.store(true, Ordering::Relaxed);
        if let Some(tx) = self.wch.cmd_tx.take() {
            let _ = tx.send(WchCommand::Disconnect);
        }
        self.ms.pending = None;
    }

    /// Draw the window and dialogs. Safe to call every frame; worker events
    /// are drained even while the window is closed so background operations
    /// finish cleanly.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
    ) -> FirmwareUiEffects {
        let mut effects = FirmwareUiEffects::default();
        self.ms.refresh_info(info);
        self.drain_wch_events(ctx, i18n);
        self.drain_ms_events(ctx, i18n, &mut effects);

        if self.open && self.tab == FirmwareTab::Ms {
            self.maybe_auto_check(i18n);
        }

        if self.open {
            let mut actions = WindowActions::default();
            let mut window_open = self.open;
            let default_pos = ctx.screen_rect().center() - egui::vec2(WINDOW_WIDTH / 2.0, 280.0);
            let window = egui::Window::new(i18n.t("burn.title"))
                .id(egui::Id::new("openterface-firmware-window"))
                .open(&mut window_open)
                .collapsible(false)
                .resizable(false)
                .default_width(WINDOW_WIDTH)
                .default_pos(default_pos)
                .frame(
                    egui::Frame::new()
                        .fill(palette::BG_PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::same(14)),
                )
                .show(ctx, |ui| {
                    ui.set_width(WINDOW_WIDTH - 28.0);
                    ui.horizontal(|ui| {
                        if preview_theme::chip(
                            ui,
                            self.tab == FirmwareTab::Wch,
                            i18n.t("burn.tab.wch"),
                            true,
                        )
                        .on_hover_text(i18n.t("burn.tab.wch_tip"))
                        .clicked()
                        {
                            actions.tab = Some(FirmwareTab::Wch);
                        }
                        if preview_theme::chip(
                            ui,
                            self.tab == FirmwareTab::Ms,
                            i18n.t("burn.tab.ms"),
                            true,
                        )
                        .on_hover_text(i18n.t("burn.tab.ms_tip"))
                        .clicked()
                        {
                            actions.tab = Some(FirmwareTab::Ms);
                        }
                    });
                    ui.add_space(6.0);
                    preview_theme::divider_horizontal(ui);
                    ui.add_space(4.0);
                    match self.tab {
                        FirmwareTab::Wch => {
                            actions.wch = draw_wch_page(ui, i18n, &mut self.wch);
                        }
                        FirmwareTab::Ms => {
                            actions.ms = draw_ms_page(ui, i18n, &mut self.ms);
                        }
                    }
                    ui.add_space(8.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if preview_theme::ghost_button(ui, i18n.t("burn.close"), true).clicked()
                            {
                                actions.close = true;
                            }
                        });
                    });
                });
            self.last_rect = window.as_ref().map(|response| response.response.rect);
            self.open = window_open && !actions.close;
            if let Some(tab) = actions.tab {
                self.tab = tab;
            }
            self.handle_window_actions(i18n, info, actions);
            if self.open {
                self.show_dialogs(ctx, i18n, info, &mut effects);
            } else {
                self.dialog = None;
                self.file_dialog = None;
            }
        } else {
            self.last_rect = None;
        }
        effects
    }

    /// Spawn the worker for a pending MS device operation after the preview
    /// app has suspended the host session.
    pub fn launch_pending_ms(&mut self) {
        let Some(launch) = self.ms.pending.take() else {
            return;
        };
        let op = match &launch.op {
            PendingMsOp::Backup { .. } => MsBusyKind::Backup,
            PendingMsOp::Write { kind, .. } => *kind,
        };
        let tx = self.ms.events_tx.clone();
        thread::spawn(move || {
            let result =
                run_ms_device_op(&launch.device, launch.chip, launch.op, &tx, &launch.cancel);
            let _ = tx.send(MsEvent::Finished { op, result });
        });
    }

    // -----------------------------------------------------------------------
    // Event handling
    // -----------------------------------------------------------------------

    fn maybe_auto_check(&mut self, i18n: &Catalog) {
        if self.ms.auto_checked
            || self.ms.busy.is_some()
            || self.ms.checking.is_some()
            || self.ms.chip == VideoChipKind::Unknown
            || !self.ms.device_available
            || self.ms.current_version.is_empty()
        {
            return;
        }
        self.ms.auto_checked = true;
        let chip = self.ms.chip;
        let current = self.ms.current_version.clone();
        self.start_ms_check(i18n, chip, current, CheckPurpose::Refresh);
    }

    fn drain_wch_events(&mut self, ctx: &egui::Context, i18n: &Catalog) {
        while let Ok(event) = self.wch.events_rx.try_recv() {
            ctx.request_repaint();
            match event {
                WchEvent::Connected(report) => {
                    self.wch.connecting = false;
                    self.wch.connected = true;
                    let name = report.name.clone();
                    self.wch.info = Some(report);
                    self.wch.progress = 0;
                    self.wch.stage.clear();
                    self.wch.last_log_key.clear();
                    let created = self.created;
                    let line = i18n.tf("burn.wch.connected", &[("chip", &name)]);
                    self.wch.log_line(created, &line);
                }
                WchEvent::ConnectFailed(error) => {
                    self.wch.connecting = false;
                    self.wch.connected = false;
                    self.wch.cmd_tx = None;
                    let mut body = i18n.tf("burn.wch.connect_failed", &[("error", &error)]);
                    if error.contains("LIBUSB_ERROR_ACCESS") {
                        body.push_str("\n\n");
                        body.push_str(i18n.t("burn.wch.udev_hint"));
                    }
                    self.wch.log_line(self.created, &body);
                    self.open_dialog(Dialog::error("burn.error", body));
                }
                WchEvent::Progress { percent, stage } => {
                    self.wch.progress = percent;
                    self.wch.stage = stage.to_string();
                    let key = wch_stage_key(&self.wch.stage);
                    if key != self.wch.last_log_key {
                        self.wch.last_log_key = key;
                        let text = self.wch.stage.clone();
                        self.wch.log_line(self.created, &text);
                    }
                }
                WchEvent::FlashFinished(result) => {
                    self.wch.flashing = false;
                    match result {
                        Ok(()) => {
                            self.wch.progress = 100;
                            self.wch.connected = false;
                            self.wch.cmd_tx = None;
                            self.wch.stage = WchStage::FlashComplete.to_string();
                            let body = i18n.t("burn.wch.flash_done").to_string();
                            self.wch.log_line(self.created, &body);
                            self.open_dialog(Dialog::success("burn.success", body));
                        }
                        Err(error) if error == "Cancelled" => {
                            let line = i18n.t("burn.ms.cancelled").to_string();
                            self.wch.log_line(self.created, &line);
                        }
                        Err(error) => {
                            let body = i18n.tf("burn.wch.flash_failed", &[("error", &error)]);
                            self.wch.log_line(self.created, &body);
                            self.open_dialog(Dialog::error("burn.error", body));
                        }
                    }
                }
                WchEvent::Disconnected => {
                    self.wch.connecting = false;
                    self.wch.connected = false;
                    self.wch.info = None;
                    self.wch.cmd_tx = None;
                    let line = i18n.t("burn.wch.disconnected").to_string();
                    self.wch.log_line(self.created, &line);
                }
            }
        }
    }

    fn drain_ms_events(
        &mut self,
        ctx: &egui::Context,
        i18n: &Catalog,
        effects: &mut FirmwareUiEffects,
    ) {
        while let Ok(event) = self.ms.events_rx.try_recv() {
            ctx.request_repaint();
            match event {
                MsEvent::CheckDone {
                    purpose,
                    current,
                    result,
                } => {
                    if self.ms.checking == Some(purpose) {
                        self.ms.checking = None;
                    }
                    if self.ms.busy.is_none()
                        && self.ms.status_key == Some("burn.ms.checking_update")
                    {
                        self.ms.status_key = None;
                    }
                    match result {
                        Ok(remote) => {
                            self.ms.latest_state = LatestState::Known(remote.version.clone());
                            self.ms.latest_error = None;
                            let comparison = net::compare_versions(&current, &remote.version);
                            self.ms.update_available = comparison == VersionComparison::Upgradable;
                            if purpose == CheckPurpose::UpdateFlow && self.open {
                                match comparison {
                                    VersionComparison::Latest => {
                                        let body = i18n
                                            .tf("burn.ms.latest_body", &[("version", &current)]);
                                        self.open_dialog(Dialog::info(
                                            "burn.ms.update_title",
                                            body,
                                        ));
                                    }
                                    VersionComparison::Upgradable => {
                                        let body = i18n.tf(
                                            "burn.ms.confirm_update_body",
                                            &[
                                                ("current", current.as_str()),
                                                ("latest", remote.version.as_str()),
                                            ],
                                        );
                                        self.open_dialog(Dialog::confirm(
                                            "burn.ms.confirm_update_title",
                                            body,
                                            "burn.ms.confirm_update_ok",
                                            DialogAction::MsConfirmUpdate(remote),
                                        ));
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            self.ms.latest_state = LatestState::Failed;
                            self.ms.latest_error = Some(error.message.clone());
                            self.ms.update_available = false;
                            if purpose == CheckPurpose::UpdateFlow && self.open {
                                if error.kind == NetErrorKind::Timeout {
                                    let body = i18n.tf("burn.ms.timeout", &[("version", &current)]);
                                    self.open_dialog(Dialog::warning("burn.ms.update_title", body));
                                } else {
                                    let body =
                                        i18n.tf("burn.ms.net_failed", &[("error", &error.message)]);
                                    self.open_dialog(Dialog::error("burn.error", body));
                                }
                            }
                        }
                    }
                }
                MsEvent::Progress { percent, stage } => {
                    if self.ms.busy.is_some() {
                        self.ms.progress = percent;
                        self.ms.stage_text = stage;
                    }
                }
                MsEvent::Finished { op, result } => {
                    self.ms.busy = None;
                    self.ms.status_key = None;
                    self.ms.stage_text.clear();
                    if self.ms.host_suspended_by_op {
                        self.ms.host_suspended_by_op = false;
                        effects.resume_host = true;
                    }
                    match result {
                        Ok(MsOutcome::Backup { path, size }) => {
                            self.ms.progress = 100;
                            let path_text = path.display().to_string();
                            let size_text = size.to_string();
                            let body = i18n.tf(
                                "burn.ms.backup_success",
                                &[("path", &path_text), ("size", &size_text)],
                            );
                            self.open_dialog(Dialog::success("burn.success", body));
                        }
                        Ok(MsOutcome::Written { chip, outcome }) => {
                            self.ms.progress = 100;
                            if chip == VideoChipKind::Ms2130s && !outcome.verify_passed {
                                let body = i18n.t("burn.ms.verify_failed").to_string();
                                self.open_dialog(Dialog::warning("burn.warning", body));
                            } else {
                                let body = i18n.t("burn.ms.success").to_string();
                                self.open_dialog(Dialog::success("burn.success", body));
                            }
                        }
                        Err(error) if error == "Cancelled" => {
                            self.ms.progress = 0;
                            let body = i18n.t("burn.ms.cancelled").to_string();
                            self.open_dialog(Dialog::warning("burn.warning", body));
                        }
                        Err(error) => {
                            let _ = op;
                            let body = i18n.tf("burn.ms.failed", &[("error", &error)]);
                            self.open_dialog(Dialog::error("burn.error", body));
                        }
                    }
                }
            }
        }
    }

    fn handle_window_actions(
        &mut self,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
        actions: WindowActions,
    ) {
        let wch = actions.wch;
        if wch.scan {
            self.handle_wch_scan(i18n);
        }
        if wch.connect {
            self.handle_wch_connect(i18n);
        }
        if wch.disconnect {
            if let Some(tx) = self.wch.cmd_tx.take() {
                let _ = tx.send(WchCommand::Disconnect);
            }
        }
        if wch.browse {
            let initial = self
                .wch
                .firmware_path
                .as_ref()
                .and_then(|path| path.parent())
                .map(Path::to_path_buf)
                .or_else(|| self.last_dir.clone())
                .unwrap_or_else(default_dir);
            self.file_dialog = Some(FileDialog::new_open(
                FileTarget::WchFirmware,
                initial,
                vec!["hex", "bin"],
            ));
        }
        if wch.flash {
            self.open_wch_confirm(i18n);
        }

        let ms_action = actions.ms;
        if ms_action.cancel {
            self.ms.cancel.store(true, Ordering::Relaxed);
        }
        if ms_action.update {
            self.ms.error_text = None;
            if !self.ms.device_available || self.ms.chip == VideoChipKind::Unknown {
                self.ms.error_text = Some(i18n.t("burn.ms.no_device").to_string());
            } else if self.ms.current_version.is_empty() {
                self.ms.error_text = Some(i18n.t("burn.ms.version_unreadable").to_string());
            } else if self.ms.checking.is_none() && self.ms.busy.is_none() {
                let chip = self.ms.chip;
                let current = self.ms.current_version.clone();
                self.start_ms_check(i18n, chip, current, CheckPurpose::UpdateFlow);
            }
        }
        if ms_action.backup {
            self.ms.error_text = None;
            if self.ms.device_available && self.ms.busy.is_none() && self.ms.checking.is_none() {
                let initial = self.last_dir.clone().unwrap_or_else(default_dir);
                self.file_dialog = Some(FileDialog::new_save(
                    FileTarget::MsBackup,
                    initial,
                    "openterface.bin",
                ));
            }
        }
        if ms_action.browse {
            let initial = self
                .ms
                .firmware_path
                .as_ref()
                .and_then(|path| path.parent())
                .map(Path::to_path_buf)
                .or_else(|| self.last_dir.clone())
                .unwrap_or_else(default_dir);
            self.file_dialog = Some(FileDialog::new_open(
                FileTarget::MsFirmware,
                initial,
                vec!["bin"],
            ));
        }
        if ms_action.write {
            self.open_ms_write_confirm(i18n);
        }
        let _ = info;
    }

    fn handle_wch_scan(&mut self, i18n: &Catalog) {
        if self.wch.connecting || self.wch.flashing {
            return;
        }
        self.wch.log_line(self.created, i18n.t("burn.wch.scanning"));
        match wch::scan_devices() {
            Ok(entries) => {
                let count = entries.len().to_string();
                self.wch.devices = entries;
                self.wch.selected = 0;
                let line = i18n.tf("burn.wch.scan_found", &[("count", &count)]);
                self.wch.log_line(self.created, &line);
            }
            Err(error) => {
                let line = i18n.tf("burn.wch.scan_failed", &[("error", &error)]);
                self.wch.log_line(self.created, &line);
                self.open_dialog(Dialog::error("burn.error", line));
            }
        }
    }

    fn handle_wch_connect(&mut self, i18n: &Catalog) {
        if self.wch.connecting || self.wch.flashing || self.wch.connected {
            return;
        }
        let Some(entry) = self.wch.devices.get(self.wch.selected) else {
            let line = i18n.t("burn.wch.no_devices").to_string();
            self.wch.log_line(self.created, &line);
            self.open_dialog(Dialog::warning("burn.warning", line));
            return;
        };
        let bus = entry.bus;
        let address = entry.address;
        self.wch.connecting = true;
        self.wch.cancel.store(false, Ordering::Relaxed);
        let (tx_cmd, rx_cmd) = channel::<WchCommand>();
        self.wch.cmd_tx = Some(tx_cmd);
        let tx = self.wch.events_tx.clone();
        let cancel = self.wch.cancel.clone();
        let line = i18n.t("burn.wch.connecting").to_string();
        self.wch.log_line(self.created, &line);
        thread::spawn(move || {
            let transport = match WchUsbTransport::open(Some(bus), Some(address)) {
                Ok(transport) => transport,
                Err(error) => {
                    let _ = tx.send(WchEvent::ConnectFailed(error));
                    return;
                }
            };
            let mut flasher = match wch::WchFlasher::new(Box::new(transport)) {
                Ok(flasher) => flasher,
                Err(error) => {
                    let _ = tx.send(WchEvent::ConnectFailed(error));
                    return;
                }
            };
            let _ = tx.send(WchEvent::Connected(flasher.report()));
            loop {
                match rx_cmd.recv() {
                    Ok(WchCommand::Flash(data)) => {
                        let mut progress = |percent: u8, stage: WchStage| {
                            let _ = tx.send(WchEvent::Progress { percent, stage });
                        };
                        let cancelled = || cancel.load(Ordering::Relaxed);
                        let result = flasher.flash(&data, &cancelled, &mut progress);
                        let _ = tx.send(WchEvent::FlashFinished(result));
                    }
                    Ok(WchCommand::Disconnect) | Err(_) => break,
                }
            }
            drop(flasher);
            let _ = tx.send(WchEvent::Disconnected);
        });
    }

    fn open_wch_confirm(&mut self, i18n: &Catalog) {
        if self.wch.flashing || self.wch.connecting {
            return;
        }
        if !self.wch.connected {
            let body = i18n.t("burn.wch.disconnected").to_string();
            self.open_dialog(Dialog::warning("burn.warning", body));
            return;
        }
        let Some(path) = self.wch.firmware_path.clone() else {
            let body = i18n.t("burn.wch.no_file").to_string();
            self.open_dialog(Dialog::warning("burn.warning", body));
            return;
        };
        let file = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        let chip = self
            .wch
            .info
            .as_ref()
            .map(|report| report.name.clone())
            .unwrap_or_else(|| "?".to_string());
        let body = i18n.tf(
            "burn.wch.flash_confirm_body",
            &[("file", &file), ("chip", &chip)],
        );
        self.open_dialog(Dialog::confirm(
            "burn.wch.flash_confirm_title",
            body,
            "burn.wch.flash_confirm_ok",
            DialogAction::WchConfirmFlash,
        ));
    }

    fn start_wch_flash(&mut self, i18n: &Catalog) {
        if self.wch.flashing || self.wch.connecting || !self.wch.connected {
            return;
        }
        let Some(path) = self.wch.firmware_path.clone() else {
            return;
        };
        match wch::load_firmware_file(&path) {
            Ok(data) if data.is_empty() => {
                let body = i18n.t("burn.wch.empty_file").to_string();
                self.open_dialog(Dialog::warning("burn.warning", body));
            }
            Ok(data) => {
                let size = data.len().to_string();
                let line = i18n.tf("burn.wch.starting", &[("size", &size)]);
                self.wch.log_line(self.created, &line);
                self.wch.flashing = true;
                self.wch.progress = 0;
                self.wch.stage.clear();
                self.wch.last_log_key.clear();
                self.wch.cancel.store(false, Ordering::Relaxed);
                let sent = self
                    .wch
                    .cmd_tx
                    .as_ref()
                    .is_some_and(|tx| tx.send(WchCommand::Flash(data)).is_ok());
                if !sent {
                    self.wch.flashing = false;
                    let body = i18n.t("burn.wch.disconnected").to_string();
                    self.open_dialog(Dialog::error("burn.error", body));
                }
            }
            Err(error) => {
                let line = i18n.tf("burn.wch.flash_failed", &[("error", &error)]);
                self.wch.log_line(self.created, &line);
                self.open_dialog(Dialog::error("burn.error", line));
            }
        }
    }

    fn open_ms_write_confirm(&mut self, i18n: &Catalog) {
        self.ms.error_text = None;
        if self.ms.busy.is_some() || matches!(self.ms.checking, Some(CheckPurpose::UpdateFlow)) {
            return;
        }
        if !self.ms.device_available || self.ms.chip == VideoChipKind::Unknown {
            self.ms.error_text = Some(i18n.t("burn.ms.no_device").to_string());
            return;
        }
        let Some(path) = self.ms.firmware_path.clone() else {
            let body = i18n.t("burn.ms.select_file_first").to_string();
            self.open_dialog(Dialog::warning("burn.warning", body));
            return;
        };
        match std::fs::read(&path) {
            Ok(data) if data.is_empty() => {
                let body = i18n.t("burn.ms.empty_file").to_string();
                self.open_dialog(Dialog::warning("burn.warning", body));
            }
            Ok(data) => {
                let file = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                let size = data.len().to_string();
                let chip = self.ms.chip.label();
                let body = i18n.tf(
                    "burn.ms.confirm_write_body",
                    &[("file", &file), ("size", &size), ("chip", chip)],
                );
                self.open_dialog(Dialog::confirm(
                    "burn.ms.confirm_write_title",
                    body,
                    "burn.ms.confirm_write_ok",
                    DialogAction::MsConfirmWrite { data },
                ));
            }
            Err(error) => {
                let body = i18n.tf("burn.ms.file_read_failed", &[("error", &error.to_string())]);
                self.open_dialog(Dialog::error("burn.error", body));
            }
        }
    }

    fn start_ms_check(
        &mut self,
        i18n: &Catalog,
        chip: VideoChipKind,
        current_version: String,
        purpose: CheckPurpose,
    ) {
        if self.ms.checking.is_some() || self.ms.busy.is_some() {
            return;
        }
        if chip == VideoChipKind::Unknown {
            let body = i18n.t("burn.ms.unsupported_chip").to_string();
            self.open_dialog(Dialog::warning("burn.warning", body));
            return;
        }
        self.ms.checking = Some(purpose);
        self.ms.latest_state = LatestState::Checking;
        self.ms.latest_error = None;
        if purpose == CheckPurpose::UpdateFlow {
            self.ms.status_key = Some("burn.ms.checking_update");
            self.ms.progress = 0;
            self.ms.stage_text.clear();
        }
        let tx = self.ms.events_tx.clone();
        thread::spawn(move || {
            let result = net::fetch_remote_firmware(chip);
            let _ = tx.send(MsEvent::CheckDone {
                purpose,
                current: current_version,
                result,
            });
        });
    }

    fn begin_ms_write(
        &mut self,
        kind: MsBusyKind,
        data: Vec<u8>,
        info: &FirmwareDeviceInfo,
        i18n: &Catalog,
        effects: &mut FirmwareUiEffects,
    ) {
        if self.ms.busy.is_some() {
            return;
        }
        let chip = info.chip;
        if chip == VideoChipKind::Unknown {
            let body = i18n.t("burn.ms.unsupported_chip").to_string();
            self.open_dialog(Dialog::error("burn.error", body));
            return;
        }
        let Some(device) = info.device.clone() else {
            let body = i18n.t("burn.ms.no_device").to_string();
            self.open_dialog(Dialog::error("burn.error", body));
            return;
        };
        self.ms.busy = Some(kind);
        self.ms.progress = 0;
        self.ms.stage_text.clear();
        self.ms.error_text = None;
        self.ms.status_key = Some(if kind == MsBusyKind::Update {
            "burn.ms.updating"
        } else {
            "burn.ms.writing_eeprom"
        });
        self.ms.cancel.store(false, Ordering::Relaxed);
        self.ms.host_suspended_by_op = true;
        self.ms.pending = Some(PendingMsLaunch {
            device,
            chip,
            cancel: self.ms.cancel.clone(),
            op: PendingMsOp::Write { kind, data },
        });
        effects.suspend_host = true;
    }

    fn request_ms_backup(
        &mut self,
        i18n: &Catalog,
        path: PathBuf,
        info: &FirmwareDeviceInfo,
    ) -> bool {
        if info.chip == VideoChipKind::Unknown {
            self.ms.error_text = Some(i18n.t("burn.ms.unsupported_chip").to_string());
            return false;
        }
        let Some(device) = info.device.clone() else {
            self.ms.error_text = Some(i18n.t("burn.ms.no_device").to_string());
            return false;
        };
        self.ms.busy = Some(MsBusyKind::Backup);
        self.ms.progress = 0;
        self.ms.stage_text.clear();
        self.ms.status_key = Some("burn.ms.reading_eeprom");
        self.ms.error_text = None;
        self.ms.cancel.store(false, Ordering::Relaxed);
        self.ms.host_suspended_by_op = true;
        self.ms.pending = Some(PendingMsLaunch {
            device,
            chip: info.chip,
            cancel: self.ms.cancel.clone(),
            op: PendingMsOp::Backup { path },
        });
        true
    }

    fn open_dialog(&mut self, dialog: Dialog) {
        self.dialog = Some(dialog);
    }

    // -----------------------------------------------------------------------
    // Dialogs
    // -----------------------------------------------------------------------

    fn show_dialogs(
        &mut self,
        ctx: &egui::Context,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
        effects: &mut FirmwareUiEffects,
    ) {
        if let Some(dialog) = self.dialog.take() {
            let mut confirmed = false;
            let mut dismissed = false;
            let title_color = match dialog.kind {
                DialogKind::Error => palette::DANGER,
                DialogKind::Warning => palette::WARNING,
                DialogKind::Success => palette::SUCCESS,
                DialogKind::Info | DialogKind::Confirm => palette::ACCENT_BRIGHT,
            };
            let modal = egui::Modal::new(egui::Id::new("openterface-burn-dialog"))
                .frame(
                    egui::Frame::new()
                        .fill(palette::BG_PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::same(16)),
                )
                .show(ctx, |ui| {
                    ui.set_width(440.0);
                    ui.label(
                        egui::RichText::new(i18n.t(dialog.title_key))
                            .size(13.0)
                            .strong()
                            .color(title_color),
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&dialog.body)
                                .size(11.5)
                                .color(palette::TEXT),
                        )
                        .wrap(),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(confirm_key) = dialog.confirm_key {
                                if preview_theme::primary_button(ui, i18n.t(confirm_key), true)
                                    .clicked()
                                {
                                    confirmed = true;
                                }
                                let cancel_key = dialog.cancel_key.unwrap_or("burn.cancel");
                                if preview_theme::ghost_button(ui, i18n.t(cancel_key), true)
                                    .clicked()
                                {
                                    dismissed = true;
                                }
                            } else if preview_theme::primary_button(ui, i18n.t("burn.close"), true)
                                .clicked()
                            {
                                dismissed = true;
                            }
                        });
                    });
                });
            if modal.should_close() && !confirmed {
                dismissed = true;
            }
            if confirmed {
                self.perform_dialog_action(i18n, info, dialog.action, effects);
            } else if !dismissed {
                self.dialog = Some(dialog);
            }
        }
        if !self.open {
            self.file_dialog = None;
            return;
        }
        self.show_file_dialog(ctx, i18n, info, effects);
    }

    fn perform_dialog_action(
        &mut self,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
        action: DialogAction,
        effects: &mut FirmwareUiEffects,
    ) {
        match action {
            DialogAction::Dismiss => {}
            DialogAction::WchConfirmFlash => self.start_wch_flash(i18n),
            DialogAction::MsConfirmUpdate(remote) => {
                self.ms.latest_state = LatestState::Known(remote.version.clone());
                self.ms.update_available = false;
                self.begin_ms_write(MsBusyKind::Update, remote.firmware, info, i18n, effects);
            }
            DialogAction::MsConfirmWrite { data } => {
                self.begin_ms_write(MsBusyKind::Write, data, info, i18n, effects);
            }
        }
    }

    fn show_file_dialog(
        &mut self,
        ctx: &egui::Context,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
        effects: &mut FirmwareUiEffects,
    ) {
        let Some(mut fd) = self.file_dialog.take() else {
            return;
        };
        if fd.needs_refresh {
            fd.refresh();
            fd.needs_refresh = false;
        }
        let mut chosen: Option<PathBuf> = None;
        let mut navigated = false;
        let mut cancelled = false;
        let modal = egui::Modal::new(egui::Id::new("openterface-burn-file-dialog"))
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_PANEL)
                    .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                    .corner_radius(10)
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ctx, |ui| {
                ui.set_width(520.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(i18n.t(fd.title_key))
                            .size(13.0)
                            .strong()
                            .color(palette::TEXT),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if preview_theme::ghost_button(ui, i18n.t("burn.cancel"), true).clicked() {
                            cancelled = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if preview_theme::ghost_button(
                        ui,
                        i18n.t("burn.file.up"),
                        fd.dir.parent().is_some(),
                    )
                    .clicked()
                    {
                        if let Some(parent) = fd.dir.parent() {
                            fd.dir = parent.to_path_buf();
                            fd.file_name.clear();
                            fd.needs_refresh = true;
                        }
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(fd.dir.display().to_string())
                                .monospace()
                                .size(10.5)
                                .color(palette::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                });
                if let Some(error) = &fd.error {
                    let text = match error {
                        FileDialogError::NameRequired => {
                            i18n.t("burn.file.name_required").to_string()
                        }
                        FileDialogError::NotFound(path) => {
                            i18n.tf("burn.file.not_found", &[("path", path)])
                        }
                        FileDialogError::Io(message) => {
                            i18n.tf("burn.file.error", &[("error", message)])
                        }
                    };
                    ui.label(egui::RichText::new(text).size(10.5).color(palette::DANGER));
                }
                egui::Frame::new()
                    .fill(palette::BG_PANEL_ALT)
                    .stroke(egui::Stroke::new(1.0_f32, palette::BORDER))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("burn-file-list")
                            .max_height(230.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if fd.entries.is_empty() && fd.error.is_none() {
                                    ui.label(
                                        egui::RichText::new(i18n.t("burn.file.empty"))
                                            .size(10.5)
                                            .color(palette::TEXT_MUTED),
                                    );
                                }
                                let len = fd.entries.len();
                                let mut enter_dir: Option<PathBuf> = None;
                                for index in 0..len {
                                    let is_dir = fd.entries[index].is_dir;
                                    let name = fd.entries[index].name.clone();
                                    let path = fd.entries[index].path.clone();
                                    let selected = !is_dir && fd.file_name == name;
                                    let label = if is_dir {
                                        format!("[+] {name}")
                                    } else {
                                        name.clone()
                                    };
                                    let response = ui.selectable_label(
                                        selected,
                                        egui::RichText::new(label).monospace().size(10.5),
                                    );
                                    if response.clicked() {
                                        if is_dir {
                                            enter_dir = Some(path.clone());
                                        } else {
                                            fd.file_name = name;
                                            fd.error = None;
                                        }
                                    }
                                    if response.double_clicked() {
                                        if path.is_dir() {
                                            enter_dir = Some(path.clone());
                                        } else {
                                            chosen = Some(path);
                                        }
                                    }
                                }
                                if let Some(dir) = enter_dir {
                                    fd.dir = dir;
                                    fd.file_name.clear();
                                    fd.needs_refresh = true;
                                    navigated = true;
                                }
                            });
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(i18n.t("burn.file.name"))
                            .size(11.0)
                            .color(palette::TEXT_MUTED),
                    );
                    let width = (ui.available_width() - 6.0).max(120.0);
                    ui.add_sized(
                        [width, 24.0],
                        egui::TextEdit::singleline(&mut fd.file_name)
                            .font(egui::FontId::monospace(11.0)),
                    );
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if fd.save_mode {
                            i18n.t("burn.file.save")
                        } else {
                            i18n.t("burn.file.open")
                        };
                        if preview_theme::primary_button(ui, label, true).clicked() {
                            match fd.confirm() {
                                Some(Ok(path)) => chosen = Some(path),
                                Some(Err(error)) => {
                                    fd.error = Some(error);
                                }
                                None => {
                                    navigated = true;
                                }
                            }
                        }
                    });
                });
            });
        if modal.should_close() && chosen.is_none() {
            cancelled = true;
        }
        if let Some(path) = chosen {
            self.apply_file_choice(i18n, info, fd.target, path, effects);
        } else if !cancelled {
            // Keep any in-dialog navigation (directory change / refresh).
            let _ = navigated;
            self.file_dialog = Some(fd);
        }
    }

    fn apply_file_choice(
        &mut self,
        i18n: &Catalog,
        info: &FirmwareDeviceInfo,
        target: FileTarget,
        path: PathBuf,
        effects: &mut FirmwareUiEffects,
    ) {
        if let Some(parent) = path.parent() {
            self.last_dir = Some(parent.to_path_buf());
        }
        match target {
            FileTarget::WchFirmware => {
                let display = path.display().to_string();
                self.wch.firmware_path = Some(path);
                let line = i18n.tf("burn.wch.file_selected", &[("path", &display)]);
                self.wch.log_line(self.created, &line);
            }
            FileTarget::MsFirmware => {
                self.ms.firmware_path = Some(path);
                self.ms.error_text = None;
            }
            FileTarget::MsBackup => {
                if self.request_ms_backup(i18n, path, info) {
                    effects.suspend_host = true;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Worker message types and state
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum WchCommand {
    Flash(Vec<u8>),
    Disconnect,
}

#[derive(Debug)]
enum WchEvent {
    Connected(WchChipReport),
    ConnectFailed(String),
    Progress { percent: u8, stage: WchStage },
    FlashFinished(Result<(), String>),
    Disconnected,
}

struct WchPage {
    devices: Vec<WchScanEntry>,
    selected: usize,
    connected: bool,
    connecting: bool,
    flashing: bool,
    info: Option<WchChipReport>,
    firmware_path: Option<PathBuf>,
    progress: u8,
    stage: String,
    last_log_key: String,
    log: Vec<String>,
    events_tx: Sender<WchEvent>,
    events_rx: Receiver<WchEvent>,
    cmd_tx: Option<Sender<WchCommand>>,
    cancel: Arc<AtomicBool>,
}

impl WchPage {
    fn new(events_tx: Sender<WchEvent>, events_rx: Receiver<WchEvent>) -> Self {
        Self {
            devices: Vec::new(),
            selected: 0,
            connected: false,
            connecting: false,
            flashing: false,
            info: None,
            firmware_path: None,
            progress: 0,
            stage: String::new(),
            last_log_key: String::new(),
            log: Vec::new(),
            events_tx,
            events_rx,
            cmd_tx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn log_line(&mut self, created: Instant, message: &str) {
        let elapsed = created.elapsed();
        let total_secs = elapsed.as_secs();
        let minutes = total_secs / 60;
        let seconds = total_secs % 60;
        let millis = elapsed.subsec_millis();
        self.log
            .push(format!("[{minutes:02}:{seconds:02}.{millis:03}] {message}"));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckPurpose {
    Refresh,
    UpdateFlow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MsBusyKind {
    Backup,
    Write,
    Update,
}

#[derive(Debug)]
enum LatestState {
    Idle,
    Checking,
    Known(String),
    Failed,
}

enum PendingMsOp {
    Backup { path: PathBuf },
    Write { kind: MsBusyKind, data: Vec<u8> },
}

struct PendingMsLaunch {
    device: DeviceInfo,
    chip: VideoChipKind,
    cancel: Arc<AtomicBool>,
    op: PendingMsOp,
}

enum MsOutcome {
    Backup {
        path: PathBuf,
        size: usize,
    },
    Written {
        chip: VideoChipKind,
        outcome: FlashOutcome,
    },
}

enum MsEvent {
    CheckDone {
        purpose: CheckPurpose,
        current: String,
        result: Result<RemoteFirmware, NetError>,
    },
    Progress {
        percent: u8,
        stage: String,
    },
    Finished {
        op: MsBusyKind,
        result: Result<MsOutcome, String>,
    },
}

struct MsPage {
    chip: VideoChipKind,
    chip_label: Option<String>,
    current_version: String,
    latest_state: LatestState,
    latest_error: Option<String>,
    update_available: bool,
    auto_checked: bool,
    device_available: bool,
    checking: Option<CheckPurpose>,
    busy: Option<MsBusyKind>,
    progress: u8,
    status_key: Option<&'static str>,
    stage_text: String,
    error_text: Option<String>,
    firmware_path: Option<PathBuf>,
    pending: Option<PendingMsLaunch>,
    host_suspended_by_op: bool,
    events_tx: Sender<MsEvent>,
    events_rx: Receiver<MsEvent>,
    cancel: Arc<AtomicBool>,
}

impl MsPage {
    fn new(events_tx: Sender<MsEvent>, events_rx: Receiver<MsEvent>) -> Self {
        Self {
            chip: VideoChipKind::Unknown,
            chip_label: None,
            current_version: String::new(),
            latest_state: LatestState::Idle,
            latest_error: None,
            update_available: false,
            auto_checked: false,
            device_available: false,
            checking: None,
            busy: None,
            progress: 0,
            status_key: None,
            stage_text: String::new(),
            error_text: None,
            firmware_path: None,
            pending: None,
            host_suspended_by_op: false,
            events_tx,
            events_rx,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn refresh_info(&mut self, info: &FirmwareDeviceInfo) {
        if info.chip != VideoChipKind::Unknown
            && info.chip != self.chip
            && self.busy.is_none()
            && self.pending.is_none()
        {
            self.chip = info.chip;
            self.current_version.clear();
            self.latest_state = LatestState::Idle;
            self.latest_error = None;
            self.update_available = false;
            self.auto_checked = false;
        }
        if let Some(label) = &info.chip_label {
            self.chip_label = Some(label.clone());
        }
        if let Some(version) = &info.current_version {
            if !version.is_empty() {
                self.current_version = version.clone();
            }
        }
        self.device_available = info.device.is_some() || self.busy.is_some();
    }
}

fn run_ms_device_op(
    device: &DeviceInfo,
    chip: VideoChipKind,
    op: PendingMsOp,
    tx: &Sender<MsEvent>,
    cancel: &Arc<AtomicBool>,
) -> Result<MsOutcome, String> {
    let mut transport = HidSessionTransport::open(device)?;
    let timing = MsTiming::default();
    let cancelled = || cancel.load(Ordering::Relaxed);
    let result: Result<MsOutcome, String> = match op {
        PendingMsOp::Backup { path } => {
            let mut progress = |percent: u8, stage: MsStage| {
                let _ = tx.send(MsEvent::Progress {
                    percent,
                    stage: stage.to_string(),
                });
            };
            match ms::backup_firmware_for_chip(
                &mut transport,
                chip,
                timing,
                &cancelled,
                &mut progress,
            ) {
                Ok(data) if data.is_empty() => Err("Invalid firmware read parameters".to_string()),
                Ok(data) => match std::fs::write(&path, &data) {
                    Ok(()) => Ok(MsOutcome::Backup {
                        path,
                        size: data.len(),
                    }),
                    Err(error) => Err(format!(
                        "Failed to save firmware file {}: {error}",
                        path.display()
                    )),
                },
                Err(error) => Err(error),
            }
        }
        PendingMsOp::Write { kind: _, data } => {
            let mut progress = |percent: u8, stage: MsStage| {
                let _ = tx.send(MsEvent::Progress {
                    percent,
                    stage: stage.to_string(),
                });
            };
            match ms::write_firmware(
                &mut transport,
                chip,
                &data,
                timing,
                &cancelled,
                &mut progress,
            ) {
                Ok(outcome) => Ok(MsOutcome::Written { chip, outcome }),
                Err(error) => Err(error),
            }
        }
    };
    transport.close();
    result
}

// ---------------------------------------------------------------------------
// Dialogs and file browser state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialogKind {
    Info,
    Success,
    Warning,
    Error,
    Confirm,
}

enum DialogAction {
    Dismiss,
    WchConfirmFlash,
    MsConfirmUpdate(RemoteFirmware),
    MsConfirmWrite { data: Vec<u8> },
}

struct Dialog {
    kind: DialogKind,
    title_key: &'static str,
    body: String,
    confirm_key: Option<&'static str>,
    cancel_key: Option<&'static str>,
    action: DialogAction,
}

impl Dialog {
    fn info(title_key: &'static str, body: String) -> Self {
        Self {
            kind: DialogKind::Info,
            title_key,
            body,
            confirm_key: None,
            cancel_key: None,
            action: DialogAction::Dismiss,
        }
    }

    fn success(title_key: &'static str, body: String) -> Self {
        Self {
            kind: DialogKind::Success,
            title_key,
            body,
            confirm_key: None,
            cancel_key: None,
            action: DialogAction::Dismiss,
        }
    }

    fn warning(title_key: &'static str, body: String) -> Self {
        Self {
            kind: DialogKind::Warning,
            title_key,
            body,
            confirm_key: None,
            cancel_key: None,
            action: DialogAction::Dismiss,
        }
    }

    fn error(title_key: &'static str, body: String) -> Self {
        Self {
            kind: DialogKind::Error,
            title_key,
            body,
            confirm_key: None,
            cancel_key: None,
            action: DialogAction::Dismiss,
        }
    }

    fn confirm(
        title_key: &'static str,
        body: String,
        confirm_key: &'static str,
        action: DialogAction,
    ) -> Self {
        Self {
            kind: DialogKind::Confirm,
            title_key,
            body,
            confirm_key: Some(confirm_key),
            cancel_key: Some("burn.cancel"),
            action,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileTarget {
    WchFirmware,
    MsFirmware,
    MsBackup,
}

#[derive(Debug)]
enum FileDialogError {
    NameRequired,
    NotFound(String),
    Io(String),
}

struct FileEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
}

struct FileDialog {
    target: FileTarget,
    title_key: &'static str,
    dir: PathBuf,
    file_name: String,
    entries: Vec<FileEntry>,
    needs_refresh: bool,
    error: Option<FileDialogError>,
    extensions: Vec<&'static str>,
    save_mode: bool,
    save_extension: Option<&'static str>,
}

impl FileDialog {
    fn new_open(target: FileTarget, dir: PathBuf, extensions: Vec<&'static str>) -> Self {
        Self {
            target,
            title_key: "burn.file.title_open",
            dir,
            file_name: String::new(),
            entries: Vec::new(),
            needs_refresh: true,
            error: None,
            extensions,
            save_mode: false,
            save_extension: None,
        }
    }

    fn new_save(target: FileTarget, dir: PathBuf, default_name: &str) -> Self {
        Self {
            target,
            title_key: "burn.file.title_save",
            dir,
            file_name: default_name.to_string(),
            entries: Vec::new(),
            needs_refresh: true,
            error: None,
            extensions: Vec::new(),
            save_mode: true,
            save_extension: Some("bin"),
        }
    }

    fn refresh(&mut self) {
        let mut entries = Vec::new();
        match std::fs::read_dir(&self.dir) {
            Ok(read_dir) => {
                for entry in read_dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    let path = entry.path();
                    let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                    let matches_extension = is_dir
                        || self.extensions.is_empty()
                        || path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| {
                                self.extensions
                                    .iter()
                                    .any(|allowed| allowed.eq_ignore_ascii_case(ext))
                            });
                    if matches_extension {
                        entries.push(FileEntry { name, path, is_dir });
                    }
                }
                entries.sort_by(|left, right| {
                    right
                        .is_dir
                        .cmp(&left.is_dir)
                        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                });
                self.error = None;
            }
            Err(error) => {
                self.error = Some(FileDialogError::Io(error.to_string()));
            }
        }
        self.entries = entries;
    }

    /// Resolve the current file name. Returns `None` when the path pointed at
    /// a directory and the dialog navigated into it instead.
    fn confirm(&mut self) -> Option<Result<PathBuf, FileDialogError>> {
        let raw = self.file_name.trim().to_string();
        if raw.is_empty() {
            return Some(Err(FileDialogError::NameRequired));
        }
        let raw_path = PathBuf::from(&raw);
        let path = if raw_path.is_absolute() {
            raw_path
        } else {
            self.dir.join(raw_path)
        };
        if path.is_dir() {
            self.dir = path;
            self.file_name.clear();
            self.needs_refresh = true;
            return None;
        }
        if self.save_mode {
            let mut path = path;
            if path.extension().is_none() {
                if let Some(extension) = self.save_extension {
                    path.set_extension(extension);
                }
            }
            // A directory whose name already carries the save extension must
            // never be handed to `fs::write` (which would fail with EISDIR);
            // navigate into it instead, matching the pre-extension check.
            if path.is_dir() {
                self.dir = path;
                self.file_name.clear();
                self.needs_refresh = true;
                return None;
            }
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() && !parent.is_dir() {
                    return Some(Err(FileDialogError::NotFound(parent.display().to_string())));
                }
            }
            return Some(Ok(path));
        }
        if !path.is_file() {
            return Some(Err(FileDialogError::NotFound(path.display().to_string())));
        }
        Some(Ok(path))
    }
}

fn default_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// Window action structs
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WindowActions {
    tab: Option<FirmwareTab>,
    close: bool,
    wch: WchPageAction,
    ms: MsPageAction,
}

#[derive(Default)]
struct WchPageAction {
    scan: bool,
    connect: bool,
    disconnect: bool,
    browse: bool,
    flash: bool,
}

#[derive(Default)]
struct MsPageAction {
    update: bool,
    backup: bool,
    write: bool,
    browse: bool,
    cancel: bool,
}

// ---------------------------------------------------------------------------
// WCH page
// ---------------------------------------------------------------------------

fn section_header(ui: &mut egui::Ui, text: &str) {
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(text)
            .size(11.5)
            .strong()
            .color(palette::TEXT),
    );
    ui.add_space(2.0);
}

fn full_width_button(
    ui: &mut egui::Ui,
    text: &str,
    enabled: bool,
    primary: bool,
) -> egui::Response {
    let (fill, text_color, stroke) = if !enabled {
        (
            palette::BG_ELEVATED,
            palette::TEXT_FAINT,
            egui::Stroke::new(1.0_f32, palette::BORDER),
        )
    } else if primary {
        (palette::ACCENT, palette::ON_ACCENT, egui::Stroke::NONE)
    } else {
        (
            palette::BG_ELEVATED,
            palette::TEXT,
            egui::Stroke::new(1.0_f32, palette::BORDER),
        )
    };
    let width = ui.available_width();
    ui.add_enabled(
        enabled,
        egui::Button::new(
            egui::RichText::new(text)
                .size(12.0)
                .strong()
                .color(text_color),
        )
        .fill(fill)
        .stroke(stroke)
        .corner_radius(6)
        .min_size(egui::vec2(width, 30.0)),
    )
}

fn draw_wch_page(ui: &mut egui::Ui, i18n: &Catalog, page: &mut WchPage) -> WchPageAction {
    let mut action = WchPageAction::default();
    let busy = page.connecting || page.flashing;
    let connected = page.connected;

    section_header(ui, i18n.t("burn.wch.device"));
    ui.horizontal(|ui| {
        if preview_theme::ghost_button(ui, i18n.t("burn.wch.scan"), !busy).clicked() {
            action.scan = true;
        }
        let selected_text = if page.devices.is_empty() {
            i18n.t("burn.wch.no_devices").to_string()
        } else {
            page.devices[page.selected.min(page.devices.len().saturating_sub(1))]
                .display
                .clone()
        };
        let combo_enabled = !busy && !connected && !page.devices.is_empty();
        let mut new_selected: Option<usize> = None;
        ui.add_enabled_ui(combo_enabled, |ui| {
            egui::ComboBox::from_id_salt("openterface-burn-wch-device")
                .width((ui.available_width() - 4.0).clamp(180.0, 440.0))
                .selected_text(egui::RichText::new(selected_text).size(11.0))
                .show_ui(ui, |ui| {
                    for (index, entry) in page.devices.iter().enumerate() {
                        if ui
                            .selectable_label(index == page.selected, &entry.display)
                            .clicked()
                        {
                            new_selected = Some(index);
                        }
                    }
                });
        });
        if let Some(index) = new_selected {
            page.selected = index;
        }
    });
    ui.horizontal(|ui| {
        let can_connect =
            !busy && !connected && page.selected < page.devices.len() && !page.devices.is_empty();
        if preview_theme::primary_button(ui, i18n.t("burn.wch.connect"), can_connect).clicked() {
            action.connect = true;
        }
        if preview_theme::ghost_button(ui, i18n.t("burn.wch.disconnect"), connected && !busy)
            .clicked()
        {
            action.disconnect = true;
        }
        if page.connecting {
            preview_theme::pill(ui, palette::ACCENT_BRIGHT, i18n.t("burn.wch.connecting"));
        }
    });

    ui.add_space(8.0);
    section_header(ui, i18n.t("burn.wch.chip_info"));
    egui::Frame::new()
        .fill(palette::BG_PANEL_ALT)
        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER))
        .corner_radius(6)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (info_text, color) = match &page.info {
                Some(report) => (report.info_text(), palette::TEXT),
                None => (
                    i18n.t("burn.wch.not_connected").to_string(),
                    palette::TEXT_MUTED,
                ),
            };
            ui.label(
                egui::RichText::new(info_text)
                    .monospace()
                    .size(10.0)
                    .color(color),
            );
        });

    ui.add_space(8.0);
    section_header(ui, i18n.t("burn.wch.firmware"));
    ui.horizontal(|ui| {
        let file_text = page
            .firmware_path
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| i18n.t("burn.no_file").to_string());
        let file_color = if page.firmware_path.is_some() {
            palette::TEXT
        } else {
            palette::TEXT_MUTED
        };
        let label_width = (ui.available_width() - 92.0).max(120.0);
        let response = ui.add_sized(
            [label_width, 22.0],
            egui::Label::new(egui::RichText::new(file_text).size(11.0).color(file_color))
                .truncate(),
        );
        if let Some(path) = &page.firmware_path {
            response.on_hover_text(path.display().to_string());
        }
        if preview_theme::ghost_button(ui, i18n.t("burn.browse"), !busy).clicked() {
            action.browse = true;
        }
    });

    ui.add_space(8.0);
    let can_flash = connected && page.firmware_path.is_some() && !busy;
    if full_width_button(ui, i18n.t("burn.wch.flash"), can_flash, true).clicked() {
        action.flash = true;
    }

    ui.add_space(6.0);
    ui.add(
        egui::ProgressBar::new(page.progress as f32 / 100.0)
            .desired_width(ui.available_width())
            .fill(palette::ACCENT)
            .show_percentage(),
    );
    let stage_text = if page.stage.is_empty() {
        " ".to_string()
    } else {
        page.stage.clone()
    };
    ui.label(
        egui::RichText::new(stage_text)
            .size(10.0)
            .color(palette::TEXT_MUTED),
    );

    ui.add_space(6.0);
    section_header(ui, i18n.t("burn.wch.log"));
    egui::Frame::new()
        .fill(palette::BG_DEEP)
        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER))
        .corner_radius(6)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("openterface-burn-wch-log")
                .stick_to_bottom(true)
                .min_scrolled_height(130.0)
                .max_height(150.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(130.0);
                    for line in &page.log {
                        ui.label(
                            egui::RichText::new(line)
                                .monospace()
                                .size(9.5)
                                .color(palette::TEXT_MUTED),
                        );
                    }
                });
        });

    action
}

fn wch_stage_key(stage: &str) -> String {
    match stage.split_once(':') {
        Some((prefix, _)) => prefix.to_string(),
        None => stage.to_string(),
    }
}

// ---------------------------------------------------------------------------
// MS page
// ---------------------------------------------------------------------------

fn version_row(
    ui: &mut egui::Ui,
    label: &str,
    value: &str,
    color: egui::Color32,
) -> egui::Response {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("{label}:"))
                .size(11.5)
                .color(palette::TEXT_MUTED),
        );
        let response = ui.add(
            egui::Label::new(egui::RichText::new(value).size(11.5).strong().color(color))
                .truncate(),
        );
        response
    })
    .inner
}

fn draw_ms_page(ui: &mut egui::Ui, i18n: &Catalog, page: &mut MsPage) -> MsPageAction {
    let mut action = MsPageAction::default();
    let busy = page.busy.is_some();
    let checking = page.checking;
    let update_locked = busy || checking.is_some();
    let other_locked = busy || matches!(checking, Some(CheckPurpose::UpdateFlow));

    ui.horizontal(|ui| {
        let chip_color = if page.chip == VideoChipKind::Unknown {
            palette::TEXT_MUTED
        } else {
            palette::ACCENT_BRIGHT
        };
        preview_theme::pill(ui, chip_color, page.chip.label());
        if page.update_available && !busy && checking.is_none() {
            preview_theme::pill(ui, palette::SUCCESS, i18n.t("burn.ms.update_available"));
        }
    });
    ui.add_space(6.0);

    let current_text = if page.current_version.is_empty() {
        i18n.t("burn.ms.not_available").to_string()
    } else {
        page.current_version.clone()
    };
    version_row(
        ui,
        i18n.t("burn.ms.current_version"),
        &current_text,
        palette::TEXT,
    );

    let (latest_text, latest_color) = match &page.latest_state {
        LatestState::Idle => (
            i18n.t("burn.ms.not_available").to_string(),
            palette::TEXT_MUTED,
        ),
        LatestState::Checking => (i18n.t("burn.ms.checking").to_string(), palette::TEXT_MUTED),
        LatestState::Known(version) => (
            version.clone(),
            if page.update_available {
                palette::SUCCESS
            } else {
                palette::TEXT
            },
        ),
        LatestState::Failed => (i18n.t("burn.ms.unknown_net").to_string(), palette::WARNING),
    };
    let latest_response = version_row(
        ui,
        i18n.t("burn.ms.latest_version"),
        &latest_text,
        latest_color,
    );
    if let Some(error) = &page.latest_error {
        latest_response.on_hover_text(error.clone());
    }

    if !page.device_available && !busy && checking.is_none() {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(i18n.t("burn.ms.no_device"))
                .size(10.5)
                .color(palette::WARNING),
        );
    }

    if busy || matches!(checking, Some(CheckPurpose::UpdateFlow)) {
        ui.add_space(8.0);
        ui.add(
            egui::ProgressBar::new(page.progress as f32 / 100.0)
                .desired_width(ui.available_width())
                .fill(palette::ACCENT)
                .show_percentage(),
        );
        let status_text = page.status_key.map(|key| i18n.t(key)).unwrap_or("");
        ui.horizontal(|ui| {
            if !status_text.is_empty() {
                ui.label(
                    egui::RichText::new(status_text)
                        .size(10.5)
                        .color(palette::TEXT_MUTED),
                );
            }
            if busy {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if preview_theme::soft_button(ui, i18n.t("burn.cancel"), palette::DANGER, true)
                        .clicked()
                    {
                        action.cancel = true;
                    }
                });
            }
        });
        if !page.stage_text.is_empty() {
            ui.label(
                egui::RichText::new(&page.stage_text)
                    .size(9.5)
                    .color(palette::TEXT_FAINT),
            );
        }
    }

    if let Some(error) = &page.error_text {
        ui.add_space(4.0);
        ui.label(egui::RichText::new(error).size(10.5).color(palette::DANGER));
    }

    ui.add_space(8.0);
    section_header(ui, i18n.t("burn.ms.firmware_file"));
    ui.horizontal(|ui| {
        let file_text = page
            .firmware_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| i18n.t("burn.no_file").to_string());
        let file_color = if page.firmware_path.is_some() {
            palette::TEXT
        } else {
            palette::TEXT_MUTED
        };
        let label_width = (ui.available_width() - 92.0).max(120.0);
        let response = ui.add_sized(
            [label_width, 22.0],
            egui::Label::new(
                egui::RichText::new(file_text)
                    .monospace()
                    .size(10.0)
                    .color(file_color),
            )
            .truncate(),
        );
        if let Some(path) = &page.firmware_path {
            response.on_hover_text(path.display().to_string());
        }
        if preview_theme::ghost_button(ui, i18n.t("burn.browse"), !other_locked).clicked() {
            action.browse = true;
        }
    });

    ui.add_space(10.0);
    let can_update = !update_locked && page.device_available && page.chip != VideoChipKind::Unknown;
    if full_width_button(ui, i18n.t("burn.ms.update_remote"), can_update, true)
        .on_hover_text(i18n.t("burn.ms.update_remote_tip"))
        .clicked()
    {
        action.update = true;
    }
    ui.add_space(4.0);
    let can_backup = !other_locked && page.device_available;
    let backup_response = full_width_button(ui, i18n.t("burn.ms.backup"), can_backup, false)
        .on_hover_text(i18n.t("burn.ms.backup_tip"));
    if backup_response.clicked() {
        action.backup = true;
    }
    ui.add_space(4.0);
    let can_write = !other_locked && page.device_available && page.chip != VideoChipKind::Unknown;
    if full_width_button(ui, i18n.t("burn.ms.write"), can_write, false)
        .on_hover_text(i18n.t("burn.ms.write_tip"))
        .clicked()
    {
        action.write = true;
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openterface-burn-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn file_dialog_open_filters_extensions_and_navigates_directories() {
        let dir = temp_dir("open");
        fs::write(dir.join("firmware.bin"), b"abc").unwrap();
        fs::write(dir.join("update.hex"), b":00000001FF").unwrap();
        fs::write(dir.join("notes.txt"), b"ignored").unwrap();
        fs::create_dir_all(dir.join("nested")).unwrap();

        let mut dialog =
            FileDialog::new_open(FileTarget::WchFirmware, dir.clone(), vec!["hex", "bin"]);
        dialog.refresh();
        let names: Vec<&str> = dialog
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert!(names.contains(&"nested"));
        assert!(names.contains(&"firmware.bin"));
        assert!(names.contains(&"update.hex"));
        assert!(!names.contains(&"notes.txt"));
        // Directories sort before files.
        assert_eq!(names.first().copied(), Some("nested"));

        // Empty name is rejected.
        assert!(matches!(
            dialog.confirm(),
            Some(Err(FileDialogError::NameRequired))
        ));
        // Non-existent file is rejected.
        dialog.file_name = "missing.bin".to_string();
        assert!(matches!(
            dialog.confirm(),
            Some(Err(FileDialogError::NotFound(_)))
        ));
        // Selecting a directory navigates into it instead of returning a path.
        dialog.file_name = "nested".to_string();
        assert!(dialog.confirm().is_none());
        assert_eq!(dialog.dir, dir.join("nested"));
        assert!(dialog.needs_refresh);
        // Existing file resolves relative to the current directory.
        dialog.dir = dir.clone();
        dialog.file_name = "firmware.bin".to_string();
        match dialog.confirm() {
            Some(Ok(path)) => assert_eq!(path, dir.join("firmware.bin")),
            other => panic!(
                "expected resolved file path, got {:?}",
                other.map(|r| r.map(|p| p.display().to_string()))
            ),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_dialog_save_appends_bin_extension_when_missing() {
        let dir = temp_dir("save");
        let mut dialog = FileDialog::new_save(FileTarget::MsBackup, dir.clone(), "openterface.bin");
        dialog.refresh();
        // Default name already carries the extension.
        match dialog.confirm() {
            Some(Ok(path)) => assert_eq!(path, dir.join("openterface.bin")),
            other => panic!("expected default save path, got {other:?}"),
        }
        // A name without an extension gets `.bin` appended.
        dialog.file_name = "backup".to_string();
        match dialog.confirm() {
            Some(Ok(path)) => assert_eq!(path, dir.join("backup.bin")),
            other => panic!("expected .bin suffix, got {other:?}"),
        }
        // An explicit extension is preserved.
        dialog.file_name = "custom.img".to_string();
        match dialog.confirm() {
            Some(Ok(path)) => assert_eq!(path, dir.join("custom.img")),
            other => panic!("expected explicit extension preserved, got {other:?}"),
        }
        // An absolute path is accepted as-is.
        let absolute = dir.join("absolute.bin");
        dialog.file_name = absolute.display().to_string();
        match dialog.confirm() {
            Some(Ok(path)) => assert_eq!(path, absolute),
            other => panic!("expected absolute path, got {other:?}"),
        }
        // Missing parent directory is rejected in save mode.
        dialog.file_name = "no-such-dir/file.bin".to_string();
        assert!(matches!(
            dialog.confirm(),
            Some(Err(FileDialogError::NotFound(_)))
        ));
        // A directory whose name carries the save extension is navigated into
        // instead of being returned as a writable file target after `.bin`
        // is appended.
        fs::create_dir_all(dir.join("existing.bin")).unwrap();
        dialog.dir = dir.clone();
        dialog.file_name = "existing".to_string();
        assert!(dialog.confirm().is_none());
        assert_eq!(dialog.dir, dir.join("existing.bin"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dialog_and_window_toggle_reset_transient_state() {
        let mut ui = FirmwareUi::default();
        assert!(!ui.is_open());
        ui.toggle();
        assert!(ui.is_open());
        ui.dialog = Some(Dialog::info("burn.error", "test".to_string()));
        ui.toggle();
        assert!(!ui.is_open());
        assert!(ui.dialog.is_none());
        assert!(ui.file_dialog.is_none());
        ui.open_wch_for_test();
        assert!(ui.is_open());
        ui.open_ms_for_test(&FirmwareDeviceInfo {
            chip: VideoChipKind::Ms2109,
            chip_label: Some("MS2109".to_string()),
            current_version: Some("25022713".to_string()),
            device: None,
        });
        assert_eq!(ui.ms.chip, VideoChipKind::Ms2109);
        assert_eq!(ui.ms.current_version, "25022713");
        assert!(ui.ms.auto_checked);
    }
}
