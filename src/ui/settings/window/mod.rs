//! 設定視窗的內容：側欄各分頁、各頁可捲動的內容與固定的底部按鈕列；視窗本身由 App 托管。
//!
//! 介面語言改了就先預覽（呼叫 `set_language`），按儲存才寫進設定，取消則還原成開窗時的語言。

mod about;
mod advanced;
mod basic;

use std::time::Instant;

use eframe::egui::{
    Align, Align2, FontId, Frame, Id, Label, Layout, Margin, Rect, RichText, Role, Sense, Stroke,
    Ui, UiBuilder, WidgetInfo, pos2, vec2,
};
use serde_json::Value;

use super::accounts_pane::AccountsPane;
use super::dialog::{Choice, confirm};
use super::env::{SettingsEnv, SettingsEvent};
use super::glossary_draft::{GlossaryDraft, commit_glossary};
use super::glossary_pane::GlossaryPane;
use super::hotkeys::HotkeyEditor;
use super::local_pane::LocalPane;
use super::quant_table::gb;
use super::service_draft::{ServiceDraft, local_model_gone};
use super::service_list::ServicePane;
use super::theme::{self, icon};
use super::widgets::{danger_button, focus_ring, footer_bar, scroll_page};
use super::{flag_setting, setting, text_setting};
use crate::config::local;
use crate::config::services::{
    LOCAL_PROVIDER, ServiceSlot, find, resolve, slot_id, str_field, validate_service,
};
use crate::config::{AdvancedText, Config, default_config, parse_advanced, py};
use crate::i18n::{current_language, language_name, set_language, t};
use crate::launcher::accounts;
use crate::launcher::install::InstallSource;
use crate::launcher::orchestrate::{Failure, LaunchStatus};
use crate::launcher::patch::PatchStatus;
use crate::local::Snapshot;
use crate::local::fit::{Fit, combined_fit};
use crate::local::hardware::effective;
use crate::local::store::Installed;
use crate::logs::log;
use crate::py::pystr;
use crate::runtime::updater::Release;
use crate::translation::errors::localized;

/// 擋下儲存的一個原因：（錯誤文案 key，format 變數）。
pub type SaveError = (String, Vec<(&'static str, String)>);

/// 設定視窗的分頁，依側欄順序。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Page {
    Basic,
    Services,
    LocalModels,
    Glossaries,
    Accounts,
    Advanced,
    About,
}

impl Page {
    const ALL: [Page; 7] = [
        Self::Basic,
        Self::Services,
        Self::LocalModels,
        Self::Glossaries,
        Self::Accounts,
        Self::Advanced,
        Self::About,
    ];

    fn title_key(self) -> &'static str {
        match self {
            Self::Basic => "settings.tab.basic",
            Self::Services => "settings.tab.services",
            Self::LocalModels => "settings.tab.local",
            Self::Glossaries => "settings.tab.glossaries",
            Self::Accounts => "settings.tab.accounts",
            Self::Advanced => "settings.tab.advanced",
            Self::About => "settings.tab.about",
        }
    }

    fn icon(self) -> char {
        match self {
            Self::Basic => icon::BASIC,
            Self::Services => icon::SERVICES,
            Self::LocalModels => icon::LOCAL,
            Self::Glossaries => icon::GLOSSARIES,
            Self::Accounts => icon::ACCOUNTS,
            Self::Advanced => icon::ADVANCED,
            Self::About => icon::ABOUT,
        }
    }
}

/// 設定視窗要 App 做的事。
#[derive(Clone, Debug, PartialEq)]
pub enum SettingsAction {
    /// 預覽 overlay 與泡泡的透明度（尚未儲存）。
    PreviewAlpha(f32),
    /// 視窗已呼叫 `set_language`，App 只需 relabel 常駐介面。
    PreviewLanguage,
    /// 手動檢查查到新版。
    UpdateFound(Vec<Release>),
    /// 點了「有新版」：開更新視窗。
    OpenUpdate,
    /// 點了「本版說明」：開本版說明視窗。
    OpenReleaseNotes,
    /// 這個視窗管的鍵（服務三鍵、術語表兩鍵、帳號、遊戲安裝位置與自動關窗、目標語言、熱鍵與開關、進階數值、`ui_language`）；不是完整設定，
    /// App 要併進目前共用的設定（`cfg.extend`），其他鍵（如 overlay 位置）不可被開窗時的舊值蓋掉。視窗該關了。
    Save(Config),
    /// 只帶這次提交的鍵（如術語表編輯畫面〔儲存〕），視窗不關；App 只呼叫 `on_save`，不呼叫 `App::apply_settings`，
    /// 因為部分設定會讓 overlay 的透明度等被重設成預設值。
    Commit(Config),
    /// 一鍵開啟這些帳號（帳號 id）；視窗不關。
    LaunchAccounts(Vec<String>),
    /// 取消；預覽中的透明度與語言已在這之前的動作還原，視窗該關了。
    Cancel,
}

/// 設定視窗的內容與編輯中的草稿；`ui` 每幀畫一次並回傳這一幀要 App 做的事。
pub struct SettingsWindow {
    /// 開窗時的 `service_slots`；寫回時保留其中認不得的鍵。
    slots_at_open: Option<Value>,
    page: Page,
    language_at_open: String,
    alpha_at_open: f64,
    target_language: String,
    hotkeys: HotkeyEditor,
    auto_show_input: bool,
    paste_hotkey: bool,
    services: ServicePane,
    local: LocalPane,
    /// 這一幀開頭取的本地模型快照；頁面與儲存檢查讀同一份。
    snapshot: Snapshot,
    glossaries: GlossaryPane,
    accounts: AccountsPane,
    advanced: AdvancedText,
    translate_system: bool,
    /// 上次按儲存被擋下的原因；顯示後隨編輯即時更新。
    errors: Vec<SaveError>,
    about: about::AboutState,
    pending: Vec<SettingsAction>,
    /// 視窗管的鍵上次寫進設定檔的值（開窗、提交、儲存時更新）。
    saved: Config,
    /// 正在問「放棄未存的變更並關閉？」。
    confirm_close: bool,
}

impl SettingsWindow {
    /// 從 `cfg` 取一份草稿，記下開窗時的介面語言與透明度。
    pub fn new(cfg: &Config) -> Self {
        let alpha = py::number(&setting(cfg, "overlay_alpha"))
            .or_else(|| py::number(&default_config()["overlay_alpha"]))
            .unwrap_or_default();
        let number = |key: &str| py::display(&setting(cfg, key));
        let mut win = Self {
            slots_at_open: cfg.get("service_slots").cloned(),
            page: Page::Basic,
            language_at_open: current_language(),
            alpha_at_open: alpha,
            target_language: text_setting(cfg, "target_language"),
            hotkeys: HotkeyEditor::from_config(cfg),
            auto_show_input: flag_setting(cfg, "auto_show_input"),
            paste_hotkey: flag_setting(cfg, "paste_hotkey"),
            services: ServicePane::new(ServiceDraft::from_config(cfg)),
            local: LocalPane::new(cfg),
            snapshot: Snapshot::default(),
            glossaries: GlossaryPane::new(GlossaryDraft::from_config(cfg)),
            accounts: AccountsPane::new(cfg),
            advanced: AdvancedText {
                fade_seconds: number("fade_seconds"),
                max_messages: number("max_messages"),
                max_parallel_translations: number("max_parallel_translations"),
                type_delay: number("type_delay"),
                overlay_alpha: alpha,
            },
            translate_system: flag_setting(cfg, "translate_system_messages"),
            errors: Vec::new(),
            about: about::AboutState::default(),
            pending: Vec::new(),
            saved: Config::new(),
            confirm_close: false,
        };
        win.saved = win.collect().0;
        win
    }

    pub fn page(&self) -> Page {
        self.page
    }

    /// 切到 `page`；正在錄熱鍵就放棄錄製。
    pub fn set_page(&mut self, page: Page) {
        if page != self.page {
            self.hotkeys.stop();
            self.page = page;
            if page == Page::Accounts {
                self.accounts.entered();
            }
        }
    }

    fn switch_page(&mut self, page: Page, env: &dyn SettingsEnv) {
        self.set_page(page);
        self.hotkeys.release(env);
    }

    /// 背景工作的結果：測試連線與模型清單轉給服務分頁，選檔結果轉給術語表分頁，選資料夾、偵測、掃描、開啟進度與自動關窗設定轉給帳號分頁，其餘由視窗自己收。
    pub fn apply(&mut self, event: &SettingsEvent) {
        match event {
            SettingsEvent::TestDone { .. } | SettingsEvent::ModelsDone { .. } => {
                self.services.apply(event);
            }
            SettingsEvent::UpdateChecked { round, result } => self.apply_update(*round, result),
            SettingsEvent::HotkeyRecorded { .. } => {
                self.hotkeys.apply(event);
            }
            SettingsEvent::GlossaryFilePicked { .. }
            | SettingsEvent::GlossarySavePathPicked { .. } => {
                self.glossaries.apply(event);
            }
            SettingsEvent::GameFolderPicked { .. } => {
                self.accounts.apply(event);
                if self.accounts.take_path_committed() {
                    let path = self.accounts.game_path_value();
                    self.saved.insert("game_path".into(), path);
                    self.commit(&["game_path"]);
                }
            }
            SettingsEvent::InstallsDetected { .. }
            | SettingsEvent::RunningAccounts { .. }
            | SettingsEvent::AccountVerified { .. }
            | SettingsEvent::PatchStatus { .. } => self.accounts.apply(event),
            // 平台更正已由 app_main 寫進設定檔：草稿與「上次存下的值」一起改，不算未存的變更
            SettingsEvent::LaunchStatus { id, status } => {
                self.accounts.apply(event);
                if let LaunchStatus::Failed(Failure::KindCorrected(kind)) = status {
                    accounts::correct_kind(&mut self.saved, id, *kind);
                }
            }
            // 另一個視窗已存檔：草稿與「上次存下的值」一起換，不算未存的變更
            SettingsEvent::LaunchAutoClose(on) => {
                self.accounts.set_auto_close(*on);
                self.saved.insert("launch_auto_close".into(), (*on).into());
            }
        }
    }

    /// 換上某份安裝在 `now` 時的更新狀態；`None` 是收起。
    pub fn set_patch_status(
        &mut self,
        source: InstallSource,
        status: Option<PatchStatus>,
        now: Instant,
    ) {
        self.accounts.set_patch_status(source, status, now);
    }

    /// 畫整個視窗內容；回傳這一幀要 App 做的事。
    pub fn ui(&mut self, ui: &mut Ui, env: &dyn SettingsEnv) -> Vec<SettingsAction> {
        self.hotkeys.release(env);
        self.snapshot = env.local_snapshot();
        let full = ui.available_rect_before_wrap();
        let (side, content) = full.split_left_right_at_x(full.left() + theme::SIDEBAR_WIDTH);
        ui.painter().rect_filled(side, 0, theme::SIDEBAR_BG);
        ui.painter().rect_filled(content, 0, theme::WINDOW_BG);
        let picked = ui
            .scope_builder(UiBuilder::new().max_rect(side), |ui| self.sidebar(ui))
            .inner;
        if let Some(page) = picked {
            self.switch_page(page, env);
        }
        self.content(ui, env, content);
        ui.advance_cursor_after_rect(full);
        if self.confirm_close {
            self.ask_discard(ui, env);
        }
        std::mem::take(&mut self.pending)
    }

    /// 有尚未存下的變更：草稿與上次寫進設定檔的內容不同，或術語表、服務、帳號編輯畫面還開著未存的修改。
    pub fn has_unsaved(&self) -> bool {
        self.collect().0 != self.saved
            || self.glossaries.unsaved().is_some()
            || self.services.unsaved()
            || self.accounts.unsaved()
    }

    /// 視窗 ✕ 或 Alt+F4：沒有未存的變更就取消；有的話改問是否放棄（回傳空，視窗留著）。
    pub fn request_close(&mut self, env: &dyn SettingsEnv) -> Vec<SettingsAction> {
        if !self.has_unsaved() {
            return self.cancel(env);
        }
        if !self.confirm_close {
            log("[settings] close blocked: unsaved changes");
            self.confirm_close = true;
        }
        Vec::new()
    }

    fn ask_discard(&mut self, ui: &Ui, env: &dyn SettingsEnv) {
        let ok = |ui: &mut Ui| danger_button(ui, &t("button.discard", &[]));
        match confirm(ui, "confirm_close", t("dialog.discard_changes", &[]), ok) {
            Choice::Open => {}
            Choice::Done(()) => {
                log("[settings] unsaved changes discarded");
                self.confirm_close = false;
                let actions = self.cancel(env);
                self.pending.extend(actions);
            }
            Choice::Cancel => {
                log("[settings] close cancelled");
                self.confirm_close = false;
            }
        }
    }

    /// 取消（〔取消〕、視窗 ✕ 或 Alt+F4）：停掉錄製，還原預覽中的透明度與介面語言，最後送 `Cancel`。
    pub fn cancel(&mut self, env: &dyn SettingsEnv) -> Vec<SettingsAction> {
        self.hotkeys.abort(env);
        let mut actions = std::mem::take(&mut self.pending);
        if self.advanced.overlay_alpha != self.alpha_at_open {
            self.advanced.overlay_alpha = self.alpha_at_open;
            actions.push(SettingsAction::PreviewAlpha(self.alpha_at_open as f32));
        }
        if current_language() != self.language_at_open {
            log(format!(
                "[ui] settings language preview reverted to {}",
                self.language_at_open
            ));
            set_language(&self.language_at_open);
            actions.push(SettingsAction::PreviewLanguage);
        }
        actions.push(SettingsAction::Cancel);
        actions
    }

    /// 介面語言換了：立刻以新語言預覽，不寫設定（按儲存才算數）。
    fn preview_language(&mut self, code: &str) {
        log(format!("[ui] settings previewing language {code}"));
        set_language(code);
        self.pending.push(SettingsAction::PreviewLanguage);
    }

    /// 草稿寫成這個視窗管的那些鍵，連同擋下儲存的原因（依序：服務、術語表、熱鍵、目標語言、進階數值）。
    fn collect(&self) -> (Config, Vec<SaveError>) {
        let mut cfg = Config::new();
        if let Some(slots) = &self.slots_at_open {
            cfg.insert("service_slots".into(), slots.clone());
        }
        self.services.draft().write_into(&mut cfg);
        self.glossaries.draft().write_into(&mut cfg);
        self.accounts.write_into(&mut cfg);
        crate::config::local::write_into(&mut cfg, self.local.settings());
        let target = pystr::strip(&self.target_language);
        self.hotkeys.write_into(&mut cfg);
        let values = [
            ("target_language", Value::from(target)),
            ("auto_show_input", self.auto_show_input.into()),
            ("paste_hotkey", self.paste_hotkey.into()),
            ("translate_system_messages", self.translate_system.into()),
        ];
        for (key, value) in values {
            cfg.insert(key.into(), value);
        }
        let plain = |key: String| (key, Vec::new());
        let mut errors: Vec<SaveError> = service_errors(&cfg).into_iter().map(plain).collect();
        errors.extend(local_errors(&cfg, &self.snapshot));
        errors.extend(self.glossaries.draft().errors());
        errors.extend(self.glossaries.unsaved());
        errors.extend(
            self.hotkeys
                .errors(self.paste_hotkey)
                .into_iter()
                .map(plain),
        );
        if target.is_empty() {
            errors.push(plain("error.need_target_language".into()));
        }
        match parse_advanced(&self.advanced) {
            Ok(values) => cfg.extend(values),
            Err(key) => errors.push(plain(key.into())),
        }
        cfg.insert("ui_language".into(), current_language().into());
        (cfg, errors)
    }

    fn save(&mut self, env: &dyn SettingsEnv) {
        let (cfg, errors) = self.collect();
        if !errors.is_empty() {
            let keys: Vec<&str> = errors.iter().map(|(key, _)| key.as_str()).collect();
            log(format!("[settings] save blocked: {}", keys.join(", ")));
            self.errors = errors;
            return;
        }
        self.hotkeys.abort(env);
        self.saved = cfg.clone();
        self.pending.push(SettingsAction::Save(cfg));
    }

    /// 把 `saved` 裡的 `keys` 推出成 `Commit`，視窗不關。
    fn commit(&mut self, keys: &[&str]) {
        let cfg: Config = keys
            .iter()
            .filter_map(|&key| Some((key.to_owned(), self.saved.get(key)?.clone())))
            .collect();
        log(format!("[settings] committed {}", keys.join(", ")));
        self.pending.push(SettingsAction::Commit(cfg));
    }

    /// 側欄：各分頁的導覽項，底部是版本號；回傳這一幀點下的分頁。
    fn sidebar(&self, ui: &mut Ui) -> Option<Page> {
        let margin = Margin {
            left: 8,
            right: 8,
            top: 8,
            bottom: 14,
        };
        Frame::new()
            .inner_margin(margin)
            .show(ui, |ui| {
                ui.set_min_height(ui.available_height());
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut picked = None;
                for page in Page::ALL {
                    if nav_item(ui, page, page == self.page).clicked() {
                        picked = Some(page);
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(14.0);
                        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
                        ui.add(Label::new(
                            RichText::new(version).size(12.0).color(theme::TEXT_MUTED),
                        ));
                    });
                });
                picked
            })
            .inner
    }

    /// 內容區：上方是目前分頁（可捲動），下方是固定的按鈕列。
    fn content(&mut self, ui: &mut Ui, env: &dyn SettingsEnv, rect: Rect) {
        let id = Id::unique("settings_footer");
        let footer_height: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(theme::FOOTER_HEIGHT);
        let split = (rect.bottom() - footer_height).max(rect.top());
        let page_rect = Rect::from_min_max(rect.min, pos2(rect.right(), split));
        let footer_rect = Rect::from_min_max(pos2(rect.left(), split), rect.max);

        ui.scope_builder(UiBuilder::new().max_rect(page_rect), |ui| {
            ui.set_clip_rect(page_rect);
            self.page_ui(ui, env);
        });

        ui.painter().hline(
            footer_rect.x_range(),
            footer_rect.top(),
            Stroke::new(1.0, theme::CARD_BORDER),
        );
        let (pad_x, pad_y) = (f32::from(theme::CONTENT_MARGIN.right), 14.0);
        let row = footer_rect.shrink2(vec2(pad_x, pad_y));
        let used = ui
            .scope_builder(
                UiBuilder::new()
                    .max_rect(row)
                    .layout(Layout::left_to_right(Align::Max)),
                |ui| self.footer(ui, env, id.with("buttons")),
            )
            .response
            .rect;
        let needed = (used.height() + 2.0 * pad_y).max(theme::FOOTER_HEIGHT);
        if (needed - footer_height).abs() > 0.5 {
            ui.data_mut(|d| d.insert_temp(id, needed));
            crate::ui::relayout(ui.ctx(), "settings footer resized");
        }
    }

    /// 按鈕列：被擋下的儲存提示在左，〔取消〕〔儲存〕靠右。
    fn footer(&mut self, ui: &mut Ui, env: &dyn SettingsEnv, buttons: Id) {
        if self.page == Page::Glossaries && self.glossaries.editing() {
            if let Some(glossary) = self.glossaries.editor_footer(ui, buttons) {
                commit_glossary(&mut self.saved, &glossary);
                self.commit(&["glossaries", "active_glossary"]);
            }
            return;
        }
        if !self.errors.is_empty() {
            self.errors = self.collect().1;
        }
        let lines: Vec<String> = self
            .errors
            .iter()
            .map(|(key, args)| localized(key, args))
            .collect();
        let (cancel, save) = footer_bar(ui, buttons, &lines, |_| {});
        if save {
            self.save(env);
        } else if cancel {
            let actions = self.cancel(env);
            self.pending.extend(actions);
        }
    }

    /// 目前分頁：頁標題加內容，各頁各自記住捲動位置。
    fn page_ui(&mut self, ui: &mut Ui, env: &dyn SettingsEnv) {
        let salt = ("settings_page", self.page);
        scroll_page(ui, salt, theme::CONTENT_MARGIN, theme::CARD_GAP, |ui| {
            let title =
                RichText::new(t(self.page.title_key(), &[])).font(theme::bold(theme::TITLE_SIZE));
            ui.add(Label::new(title));
            ui.add_space(6.0);
            match self.page {
                Page::Basic => self.basic_page(ui, env),
                Page::Services => {
                    // 目標語言還空著時比照精靈，用介面語言測，不送出沒有語言的提示詞
                    let target = match pystr::strip(&self.target_language) {
                        "" => language_name(&current_language()),
                        target => target.to_owned(),
                    };
                    let (saved, snapshot) = (&self.saved, &self.snapshot);
                    let check = |service: &Value| {
                        let cfg = with_service(saved, service);
                        let plain = |key: String| (key, Vec::new());
                        let mut errors: Vec<SaveError> =
                            service_errors(&cfg).into_iter().map(plain).collect();
                        errors.extend(local_errors(&cfg, snapshot));
                        errors
                    };
                    self.services.ui(ui, env, snapshot, &target, &check);
                    if let Some(service) = self.services.take_committed() {
                        log(format!(
                            "[settings] service {} committed",
                            str_field(&service, "id")
                        ));
                        self.saved = with_service(&self.saved, &service);
                        self.commit(&["services", "default_service", "service_slots"]);
                    }
                    if self.services.take_open_local() {
                        self.switch_page(Page::LocalModels, env);
                    }
                }
                Page::LocalModels => {
                    let services = &self.services.draft().services;
                    self.local.ui(ui, env, &self.snapshot, services);
                }
                Page::Glossaries => self.glossaries.ui(ui, env),
                Page::Accounts => {
                    self.accounts.ui(ui, env);
                    if let Some(account) = self.accounts.take_committed() {
                        let mut saved = accounts::stored(&self.saved);
                        accounts::upsert(&mut saved, account);
                        accounts::store(&mut self.saved, &saved);
                        self.commit(&["accounts"]);
                    }
                    if let Some(id) = self.accounts.take_launch() {
                        self.pending.push(SettingsAction::LaunchAccounts(vec![id]));
                    }
                }
                Page::Advanced => self.advanced_page(ui),
                Page::About => self.about_page(ui, env),
            }
        });
    }
}

/// `saved` 併入對話框存好的 `service`（含「清單原本是空的就接手預設」）後會寫進檔案的內容。
fn with_service(saved: &Config, service: &Value) -> Config {
    let mut draft = ServiceDraft::from_config(saved);
    draft.merge_service(service.clone());
    let mut cfg = saved.clone();
    draft.write_into(&mut cfg);
    cfg
}

/// 預設服務與三個用途實際指到的服務各自缺哪些必填欄位（錯誤文案 key，去重）；連預設服務都沒有就只回 `error.need_service`。
fn service_errors(cfg: &Config) -> Vec<String> {
    let default = cfg.get("default_service").and_then(Value::as_str);
    if find(cfg, default).is_none() {
        return vec!["error.need_service".into()];
    }
    let slot_ids = ServiceSlot::ALL.iter().map(|&slot| slot_id(cfg, slot));
    let mut errors: Vec<String> = Vec::new();
    for service in std::iter::once(default)
        .chain(slot_ids)
        .filter_map(|id| find(cfg, id))
    {
        for error in validate_service(service) {
            if !errors.contains(&error) {
                errors.push(error);
            }
        }
    }
    errors
}

/// 本地服務的儲存檢查：用到的模型已不在；各用途用到的不同模型加總放不下目前的記憶體（沒量過 VRAM 或全都已經跑著時不擋）。
fn local_errors(cfg: &Config, snapshot: &Snapshot) -> Vec<SaveError> {
    let mut errors: Vec<SaveError> = Vec::new();
    let default = cfg.get("default_service").and_then(Value::as_str);
    let slot_ids = ServiceSlot::ALL.iter().map(|&slot| slot_id(cfg, slot));
    let mut checked: Vec<&str> = Vec::new();
    for service in std::iter::once(default)
        .chain(slot_ids)
        .filter_map(|id| find(cfg, id))
    {
        let id = str_field(service, "id");
        if local_model_gone(service, snapshot) && !checked.contains(&id) {
            let name = str_field(service, "name").to_owned();
            errors.push(("error.local_model_missing".into(), vec![("name", name)]));
        }
        checked.push(id);
    }

    let mut models: Vec<&Installed> = Vec::new();
    for slot in ServiceSlot::ALL {
        let spec = resolve(cfg, slot);
        if let Some(m) = (spec.provider == LOCAL_PROVIDER)
            .then(|| snapshot.ready_model(&spec.model))
            .flatten()
            && !models.iter().any(|seen| seen.id == m.id)
        {
            models.push(m);
        }
    }
    let settings = local::settings(cfg);
    let needs: Vec<_> = models
        .iter()
        .map(|m| (snapshot.model_need(m, &settings), m.manifest.moe))
        .collect();
    let all_running = models.iter().all(|m| snapshot.running.contains(&m.id));
    if models.len() >= 2
        && snapshot.hardware.measured
        && !all_running
        && combined_fit(&needs, &snapshot.hardware) == Fit::NoFit
    {
        let (vram, ram) = effective(&snapshot.hardware);
        let list = models
            .iter()
            .zip(&needs)
            .map(|(m, (need, _))| {
                let size = gb(need.total());
                let key = if need.estimated() {
                    "error.local_over_capacity_item_estimated"
                } else {
                    "error.local_over_capacity_item_measured"
                };
                t(
                    key,
                    &[("name", &m.manifest.display_name()), ("size", &size)],
                )
            })
            .collect::<Vec<_>>()
            .join(&t("local.list_separator", &[]));
        errors.push((
            "error.local_over_capacity".into(),
            vec![("models", list), ("vram", gb(vram)), ("ram", gb(ram))],
        ));
    }
    errors
}

/// 側欄的一個導覽項：圖示加名稱；選中的有底色與左側 `ACCENT` 指示條。
fn nav_item(ui: &mut Ui, page: Page, selected: bool) -> eframe::egui::Response {
    let label = t(page.title_key(), &[]);
    let size = vec2(ui.available_width(), theme::NAV_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Tab, ui.is_enabled(), selected, &label));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let radius = theme::CONTROL_RADIUS;
        if selected {
            painter.rect_filled(rect, radius, theme::NAV_SELECTED);
            let bar = Rect::from_min_max(
                pos2(rect.left(), rect.top() + 12.0),
                pos2(rect.left() + 3.0, rect.bottom() - 12.0),
            );
            painter.rect_filled(bar, 2, theme::ACCENT);
        } else if response.hovered() {
            painter.rect_filled(rect, radius, theme::NAV_HOVER);
        }
        let color = if selected || response.hovered() {
            theme::TEXT
        } else {
            theme::NAV_TEXT
        };
        let x = rect.left() + 14.0;
        painter.text(
            pos2(x + 8.0, rect.center().y),
            Align2::CENTER_CENTER,
            page.icon(),
            theme::icons(16.0),
            color,
        );
        painter.text(
            pos2(x + 16.0 + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(theme::TEXT_SIZE),
            color,
        );
    }
    focus_ring(ui, &response, theme::CONTROL_RADIUS);
    response
}
