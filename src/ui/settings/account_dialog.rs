//! 帳號新增／編輯對話框：名稱、密碼（可顯示）；名稱空白、重名或新帳號沒填密碼時停用〔儲存〕，存檔前在背景登入驗證並判斷帳號類型。

use eframe::egui::text_edit::TextEditState;
use eframe::egui::{Context, Frame, Id, Margin, Ui};
use zeroize::Zeroizing;

use super::dialog::{Choice, DialogSpec, confirm, dialog};
use super::env::{Round, SettingsEnv, VerifyError};
use super::fields::{secret_field, text_field};
use super::launch_window::login_error_text;
use super::service_form::form_row;
use super::theme;
use super::widgets::{hint, primary_button, secondary_button};
use crate::i18n::t;
use crate::launcher::accounts::{decrypt_password, encrypt_password};
use crate::launcher::{Account, AccountKind};
use crate::logs::log;
use crate::py::pystr;

/// 開著的帳號對話框；明文密碼只在這裡，丟掉對話框時連同輸入框的狀態一起清掉。刻意不實作 `Debug`。
pub(super) struct AccountDialog {
    /// 開啟時的帳號；新增時名稱與密碼都是空的。
    original: Account,
    is_new: bool,
    name: String,
    password: String,
    revealed: bool,
    /// 密碼輸入框所在的 `Context` 與 Id；egui 的復原紀錄會留著明文，丟掉對話框時要清掉。
    password_field: Option<(Context, Id)>,
    /// 加密失敗的系統錯誤。
    crypt_error: Option<String>,
    verification: Round,
    /// 驗證沒過的原因（已翻譯）。
    verify_error: Option<String>,
    /// 等使用者確認要不要登入正在遊戲中的帳號；帶著要送出的密碼。
    confirming: Option<Zeroizing<String>>,
    /// 驗證中那一輪送出的密碼；回報帳號正在遊戲中時沿用來確認。
    sent: Option<Zeroizing<String>>,
    /// 驗證出的類型；下一次 `show` 存檔。
    detected: Option<AccountKind>,
}

impl AccountDialog {
    /// 新增帳號；類型等驗證後決定。`id` 是新帳號的 id。
    pub(super) fn new(id: String) -> Self {
        let original = Account {
            id,
            name: String::new(),
            kind: AccountKind::Official,
            password_dpapi: String::new(),
        };
        Self::open(original, true)
    }

    /// 編輯既有帳號；密碼欄留空就沿用原本的密碼。
    pub(super) fn edit(account: &Account) -> Self {
        Self::open(account.clone(), false)
    }

    fn open(original: Account, is_new: bool) -> Self {
        Self {
            name: original.name.clone(),
            original,
            is_new,
            password: String::new(),
            revealed: false,
            password_field: None,
            crypt_error: None,
            verification: Round::new("account verification"),
            verify_error: None,
            confirming: None,
            sent: None,
            detected: None,
        }
    }

    /// 開啟時的帳號 id。
    pub(super) fn id(&self) -> &str {
        &self.original.id
    }

    /// 有尚未存下的修改。
    pub(super) fn unsaved(&self) -> bool {
        self.name != self.original.name || !self.password.is_empty()
    }

    /// 畫對話框；`accounts` 是目前的帳號清單，用來擋重名；`launching` 是這個帳號正在啟動中。驗證過才回傳加密後的帳號。
    pub(super) fn show(
        &mut self,
        ui: &Ui,
        accounts: &[Account],
        env: &dyn SettingsEnv,
        launching: bool,
    ) -> Choice<Account> {
        let busy = self.verification.busy();
        let name_error = self.name_error(accounts);
        let password_error =
            (self.is_new && self.password.is_empty()).then_some("error.need_password");
        let valid = name_error.is_none() && password_error.is_none();
        let title = if self.is_new {
            "accounts.new_title"
        } else {
            "accounts.edit_title"
        };
        let spec = DialogSpec {
            salt: "account_dialog",
            width: theme::ACCOUNT_DIALOG_WIDTH,
            title: t(title, &[]),
            closable: true,
            pinned_top: true,
        };
        let shown = dialog(
            ui,
            spec,
            |ui| {
                Frame::new()
                    .inner_margin(Margin {
                        left: 20,
                        right: 20,
                        top: 8,
                        bottom: 16,
                    })
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 12.0;
                        ui.add_enabled_ui(!busy, |ui| self.body(ui, name_error, password_error));
                        if busy {
                            hint(ui, &t("accounts.verifying", &[]), theme::TEXT_SECONDARY);
                        } else if let Some(error) = &self.verify_error {
                            hint(ui, error, theme::ERROR);
                        }
                    });
            },
            |ui| {
                let cancel = secondary_button(ui, &t("button.cancel", &[])).clicked();
                let ok = ui
                    .add_enabled_ui(valid && !busy, |ui| {
                        primary_button(ui, &t("button.save", &[]))
                    })
                    .inner
                    .clicked();
                (ok, cancel)
            },
        );
        let (ok, cancel) = shown.footer;
        if cancel || shown.cancel {
            self.verification.cancel();
            self.sent = None;
            return Choice::Cancel;
        }
        if ok && valid && !busy {
            // 不寫回開啟時的快照：對話框開著時平台可能已被啟動更正
            if self.unchanged() {
                log(format!(
                    "[settings] account {} unchanged, dialog closed",
                    self.original.id
                ));
                return Choice::Cancel;
            }
            self.submit(env, launching);
        }
        self.confirm_running(ui, env);
        match self.detected.take() {
            Some(kind) => self.save(kind),
            None => Choice::Open,
        }
    }

    /// 驗證結果回來；過期或對話框已取消的結果丟掉。
    pub(super) fn verified(&mut self, round: u64, result: &Result<AccountKind, VerifyError>) {
        if !self.verification.finish(round) {
            return;
        }
        let sent = self.sent.take();
        match result {
            Ok(kind) => self.detected = Some(*kind),
            Err(VerifyError::Running) => self.confirming = sent,
            Err(VerifyError::Login(e)) => self.verify_error = Some(login_error_text(e)),
        }
    }

    fn body(&mut self, ui: &mut Ui, name_error: Option<&str>, password_error: Option<&str>) {
        // 說明的是按儲存時的行為，不屬於任何一個欄位
        hint(ui, &t("accounts.hint_verify", &[]), theme::TEXT_SECONDARY);
        form_row(ui, &t("accounts.field_name", &[]), true, |ui, label| {
            let field = text_field(ui, &mut self.name).labelled_by(label);
            if field.changed() {
                self.verify_error = None;
            }
            if let Some(key) = name_error {
                hint(ui, &t(key, &[]), theme::ERROR);
            }
        });
        let label = t("accounts.field_password", &[]);
        form_row(ui, &label, self.is_new, |ui, label| {
            let (show, hide) = (t("button.show", &[]), t("button.hide", &[]));
            let field = secret_field(ui, &mut self.password, &mut self.revealed, &show, &hide)
                .labelled_by(label);
            if field.changed() {
                self.verify_error = None;
            }
            self.password_field = Some((ui.ctx().clone(), field.id));
            if let Some(key) = password_error {
                hint(ui, &t(key, &[]), theme::ERROR);
            } else if !self.is_new {
                hint(ui, &t("accounts.password_keep", &[]), theme::TEXT_SECONDARY);
            }
            if let Some(error) = &self.crypt_error {
                let text = t("error.password_encrypt_failed", &[("error", error)]);
                hint(ui, &text, theme::ERROR);
            }
        });
    }

    /// 名稱沒過的原因：空白、含空格或登入訊息送不出的字元，或與其他帳號同名（不分 ASCII 大小寫）。
    fn name_error(&self, accounts: &[Account]) -> Option<&'static str> {
        let name = pystr::strip(&self.name);
        if name.is_empty() {
            return Some("error.need_name");
        }
        // 登入訊息以空格分隔帳號名且只能送 Latin-1，啟動參數也以空格切段
        if !name
            .chars()
            .all(|c| u32::from(c) <= 0xFF && !c.is_whitespace() && !c.is_control())
        {
            return Some("error.account_name_invalid");
        }
        accounts
            .iter()
            .any(|a| a.id != self.original.id && pystr::strip(&a.name).eq_ignore_ascii_case(name))
            .then_some("error.account_name_taken")
    }

    /// 編輯時名稱與密碼都沒改，不必再驗證。
    fn unchanged(&self) -> bool {
        !self.is_new
            && self.password.is_empty()
            && pystr::strip(&self.name) == pystr::strip(&self.original.name)
    }

    /// 送出驗證；帳號正在啟動中就先問。
    fn submit(&mut self, env: &dyn SettingsEnv, launching: bool) {
        self.verify_error = None;
        let Some(password) = self.login_password() else {
            return;
        };
        if launching {
            self.confirming = Some(password);
        } else {
            self.verify(env, password, false);
        }
    }

    /// 驗證用的密碼：有輸入就用輸入的，否則解開原本存的；解不開就請使用者重新輸入。
    fn login_password(&mut self) -> Option<Zeroizing<String>> {
        if !self.password.is_empty() {
            return Some(Zeroizing::new(self.password.clone()));
        }
        match decrypt_password(&self.original.password_dpapi) {
            Ok(password) => Some(password),
            Err(e) => {
                log(format!(
                    "[settings] account {} saved password unreadable: {}",
                    self.original.id, e.0
                ));
                self.verify_error = Some(t("accounts.password_unreadable", &[]));
                None
            }
        }
    }

    fn verify(&mut self, env: &dyn SettingsEnv, password: Zeroizing<String>, confirmed: bool) {
        log(format!(
            "[settings] verifying account {} (new={})",
            self.original.id, self.is_new
        ));
        let round = self.verification.start();
        let name = pystr::strip(&self.name).to_owned();
        self.sent = Some(password.clone());
        env.verify_account(round, self.original.id.clone(), name, password, confirmed);
    }

    /// 帳號正在遊戲中時的確認框：繼續才登入，取消回到對話框。
    fn confirm_running(&mut self, ui: &Ui, env: &dyn SettingsEnv) {
        if self.confirming.is_none() {
            return;
        }
        let name = pystr::strip(&self.name);
        let question = t("accounts.confirm_verify_running", &[("name", name)]);
        let choice = confirm(ui, "confirm_verify_account", question, |ui| {
            primary_button(ui, &t("button.continue", &[]))
        });
        let id = &self.original.id;
        match choice {
            Choice::Open => {}
            Choice::Cancel => {
                log(format!(
                    "[settings] running account verification cancelled: {id}"
                ));
                self.confirming = None;
            }
            Choice::Done(()) => {
                log(format!(
                    "[settings] running account verification confirmed: {id}"
                ));
                if let Some(password) = self.confirming.take() {
                    self.verify(env, password, true);
                }
            }
        }
    }

    fn save(&mut self, kind: AccountKind) -> Choice<Account> {
        let mut account = self.original.clone();
        account.kind = kind;
        account.name = pystr::strip(&self.name).to_owned();
        let changed = !self.password.is_empty();
        if changed {
            match encrypt_password(&self.password) {
                Ok(encrypted) => account.password_dpapi = encrypted,
                Err(e) => {
                    log(format!(
                        "[settings] account {} not saved: {}",
                        account.id, e.0
                    ));
                    self.crypt_error = Some(e.0);
                    return Choice::Open;
                }
            }
        }
        log(format!(
            "[settings] account {} saved (kind={:?}, new={}, password_changed={changed})",
            account.id, account.kind, self.is_new
        ));
        Choice::Done(account)
    }
}

impl Drop for AccountDialog {
    // 存好、取消與關掉設定視窗都會走到這裡；`Context` 與 overlay 共用，不清的話明文會留到程式結束
    fn drop(&mut self) {
        if let Some((ctx, id)) = &self.password_field {
            ctx.data_mut(|d| d.remove::<TextEditState>(*id));
        }
    }
}
