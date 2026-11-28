//! 設定視窗的「遊戲帳號」分頁：帳號清單、執行中標記、新增／編輯對話框的驗證、遊戲位置與自動關窗開關。

use crate::common;

use eframe::egui;
use eframe::egui::accesskit::{Role, Toggled};
use eframe::egui::text_edit::TextEditState;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use common::kittest::{click, click_in_dialog, click_nth, has_label, run, text_sections, tr};
use common::settings_env::FakeEnv;
use common::settings_window::{State, custom_cfg, harness as window_harness};
use wizard101_chat_translator::config::Config;
use wizard101_chat_translator::game::process::PROCESS_NAME;
use wizard101_chat_translator::i18n;
use wizard101_chat_translator::launcher::accounts::{
    decrypt_password, encrypt_password, set_launch_auto_close, store, stored,
};
use wizard101_chat_translator::launcher::install::{Install, InstallSource};
use wizard101_chat_translator::launcher::login::LoginError;
use wizard101_chat_translator::launcher::orchestrate::{Failure, LaunchStatus};
use wizard101_chat_translator::launcher::patch::PatchStatus;
use wizard101_chat_translator::launcher::{Account, AccountKind};
use wizard101_chat_translator::ui::settings::env::{SettingsEvent, VerifyError};
use wizard101_chat_translator::ui::settings::launch_window::status_text;
use wizard101_chat_translator::ui::settings::patch_card;
use wizard101_chat_translator::ui::settings::theme;
use wizard101_chat_translator::ui::settings::widgets::card_label;
use wizard101_chat_translator::ui::settings::window::{Page, SettingsAction, SettingsWindow};

const LANGUAGE: &str = "en-US";

fn account(id: &str, name: &str, kind: AccountKind) -> Account {
    Account {
        id: id.into(),
        name: name.into(),
        kind,
        password_dpapi: "00".into(),
    }
}

/// alice（官網）與 bob（Steam），密碼都存成解得開的 `"old"`。
fn readable_accounts() -> Vec<Account> {
    let password_dpapi = encrypt_password("old").unwrap();
    two_accounts()
        .into_iter()
        .map(|a| Account {
            password_dpapi: password_dpapi.clone(),
            ..a
        })
        .collect()
}

fn two_accounts() -> Vec<Account> {
    vec![
        account("a", "alice", AccountKind::Official),
        account("b", "bob", AccountKind::Steam),
    ]
}

/// 打開帳號分頁，背景偵測與掃描還沒回來。
fn open_pending(accounts: &[Account], env: FakeEnv) -> Harness<'static, State> {
    i18n::set_language(LANGUAGE);
    let mut cfg: Config = custom_cfg();
    store(&mut cfg, accounts);
    let mut h = window_harness(&cfg, env, egui::vec2(840.0, 660.0), LANGUAGE);
    h.state_mut().win.set_page(Page::Accounts);
    run(&mut h);
    h
}

/// 打開帳號分頁，並把 `env` 的安裝位置與執行中帳號當成背景結果送回。
fn open(accounts: &[Account], env: FakeEnv) -> Harness<'static, State> {
    let mut h = open_pending(accounts, env);
    let installs = h.state().env.installs.clone();
    let names = h.state().env.running.clone();
    apply(&mut h, SettingsEvent::InstallsDetected { installs });
    apply(&mut h, SettingsEvent::RunningAccounts { names });
    h
}

fn apply(h: &mut Harness<State>, event: SettingsEvent) {
    h.state_mut().win.apply(&event);
    run(h);
}

fn verifications(h: &Harness<State>) -> Vec<(u64, String, String, bool)> {
    h.state().env.verifications.borrow().clone()
}

/// 把最後一次驗證要求的結果送回。
fn verified(h: &mut Harness<State>, result: Result<AccountKind, VerifyError>) {
    let round = verifications(h).last().expect("verification sent").0;
    apply(h, SettingsEvent::AccountVerified { round, result });
}

fn dialog_open(h: &Harness<State>, title: &str) -> bool {
    h.query_by_role_and_label(Role::Dialog, title).is_some()
}

/// 新增帳號 carol（名稱前後帶空白）、密碼 s3cret，按儲存。
fn save_new_carol(h: &mut Harness<State>) {
    click(h, Role::Button, &tr("button.add_account"));
    replace_text(h, &tr("accounts.field_name"), "  carol ");
    replace_text(h, &tr("accounts.field_password"), "s3cret");
    click_in_dialog(h, &tr("accounts.new_title"), &tr("button.save"));
}

fn launch_status(h: &mut Harness<State>, id: &str, status: LaunchStatus) {
    let id = id.into();
    apply(h, SettingsEvent::LaunchStatus { id, status });
}

/// 把 `label` 欄位整個換成 `text`。
fn replace_text(h: &mut Harness<State>, label: &str, text: &str) {
    h.get_by_label(label).click();
    run(h);
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.key_press(egui::Key::Backspace);
    if !text.is_empty() {
        h.event(egui::Event::Text(text.into()));
    }
    run(h);
}

fn dialog_save_disabled(h: &Harness<State>, title: &str) -> bool {
    let dialog = h.get_by_role_and_label(Role::Dialog, title);
    dialog
        .get_by_role_and_label(Role::Button, &tr("button.save"))
        .accesskit_node()
        .is_disabled()
}

/// 由上往下數第 `index` 顆〔啟動〕是否停用。
fn launch_disabled(h: &Harness<State>, index: usize) -> bool {
    let label = tr("button.launch");
    let mut nodes: Vec<_> = h
        .query_all_by_role_and_label(Role::Button, &label)
        .collect();
    nodes.sort_by(|a, b| a.rect().top().total_cmp(&b.rect().top()));
    nodes[index].accesskit_node().is_disabled()
}

fn commits(h: &Harness<State>) -> Vec<Config> {
    h.state()
        .actions
        .iter()
        .filter_map(|a| match a {
            SettingsAction::Commit(cfg) => Some(cfg.clone()),
            _ => None,
        })
        .collect()
}

/// 一個可用的安裝資料夾（有用戶端主程式與遊戲資料）。
fn fake_install() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("Data").join("GameData")).unwrap();
    std::fs::create_dir_all(dir.path().join("Bin")).unwrap();
    std::fs::write(dir.path().join("Bin").join(PROCESS_NAME), b"").unwrap();
    dir
}

fn deliver_folder(h: &mut Harness<State>, path: &std::path::Path) {
    let round = *h
        .state()
        .env
        .folder_picks
        .borrow()
        .last()
        .expect("picker opened");
    h.state_mut().win.apply(&SettingsEvent::GameFolderPicked {
        round,
        path: Some(path.to_path_buf()),
    });
    run(h);
}

#[test]
fn accounts_page_lists_saved_accounts() {
    let h = open(&two_accounts(), FakeEnv::default());
    assert!(has_label(
        &h,
        &card_label("alice", &[tr("accounts.kind_official")])
    ));
    assert!(has_label(
        &h,
        &card_label("bob", &[tr("accounts.kind_steam")])
    ));
    assert!(has_label(&h, &tr("accounts.steam_limit")));
}

#[test]
fn blank_name_blocks_save() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    let title = tr("accounts.edit_title");
    assert!(!dialog_save_disabled(&h, &title));
    replace_text(&mut h, &tr("accounts.field_name"), "   ");
    let error = tr("error.need_name");
    assert_eq!(text_sections(&h, &error)[0].1, theme::ERROR);
    assert!(dialog_save_disabled(&h, &title));
}

#[test]
fn name_with_a_space_or_unsendable_characters_blocks_save() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    let title = tr("accounts.edit_title");
    let error = tr("error.account_name_invalid");
    for bad in ["al ice", "alice王", "ali\tce"] {
        replace_text(&mut h, &tr("accounts.field_name"), bad);
        assert_eq!(text_sections(&h, &error)[0].1, theme::ERROR, "{bad:?}");
        assert!(dialog_save_disabled(&h, &title));
    }
    replace_text(&mut h, &tr("accounts.field_name"), " alicé.2 ");
    assert!(!has_label(&h, &error));
    assert!(!dialog_save_disabled(&h, &title));
}

#[test]
fn duplicate_name_blocks_save() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 1);
    let title = tr("accounts.edit_title");
    replace_text(&mut h, &tr("accounts.field_name"), " ALICE ");
    let error = tr("error.account_name_taken");
    assert_eq!(text_sections(&h, &error)[0].1, theme::ERROR);
    assert!(dialog_save_disabled(&h, &title));
    replace_text(&mut h, &tr("accounts.field_name"), "bob");
    assert!(!has_label(&h, &error));
    assert!(!dialog_save_disabled(&h, &title));
}

#[test]
fn new_account_needs_a_password() {
    let mut h = open(&[], FakeEnv::default());
    click(&mut h, Role::Button, &tr("button.add_account"));
    replace_text(&mut h, &tr("accounts.field_name"), "carol");
    assert!(has_label(&h, &tr("error.need_password")));
    assert!(dialog_save_disabled(&h, &tr("accounts.new_title")));
}

#[test]
fn saving_a_new_account_verifies_then_commits_the_detected_kind() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    let sent: Vec<_> = verifications(&h)
        .into_iter()
        .map(|(_, name, password, confirmed)| (name, password, confirmed))
        .collect();
    assert_eq!(sent, [("carol".to_owned(), "s3cret".to_owned(), false)]);
    assert!(commits(&h).is_empty());
    assert!(has_label(&h, &tr("accounts.verifying")));
    assert!(dialog_save_disabled(&h, &tr("accounts.new_title")));
    let name_field = tr("accounts.field_name");
    assert!(h.get_by_label(&name_field).accesskit_node().is_disabled());

    verified(&mut h, Ok(AccountKind::Steam));
    let commits = commits(&h);
    assert_eq!(commits.len(), 1);
    let saved = stored(&commits[0]);
    assert_eq!(saved.len(), 3);
    let carol = &saved[2];
    assert_eq!(
        (carol.name.as_str(), carol.kind),
        ("carol", AccountKind::Steam)
    );
    assert_ne!(carol.password_dpapi, "s3cret");
    assert_eq!(
        decrypt_password(&carol.password_dpapi).unwrap().as_str(),
        "s3cret"
    );
    assert!(!dialog_open(&h, &tr("accounts.new_title")));
    assert!(!h.state().win.has_unsaved());
}

#[test]
fn wrong_credentials_stay_in_the_dialog() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    verified(
        &mut h,
        Err(VerifyError::Login(LoginError::WrongCredentials)),
    );
    let title = tr("accounts.new_title");
    assert!(dialog_open(&h, &title));
    let error = tr("launch.wrong_credentials");
    assert_eq!(text_sections(&h, &error)[0].1, theme::ERROR);
    assert!(!has_label(&h, &tr("accounts.verifying")));
    assert!(commits(&h).is_empty());
    assert!(!dialog_save_disabled(&h, &title));
    click_in_dialog(&mut h, &title, &tr("button.save"));
    assert_eq!(verifications(&h).len(), 2);
}

#[test]
fn editing_a_field_clears_the_verification_error() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    verified(
        &mut h,
        Err(VerifyError::Login(LoginError::WrongCredentials)),
    );
    let error = tr("launch.wrong_credentials");
    assert!(has_label(&h, &error));
    replace_text(&mut h, &tr("accounts.field_password"), "other");
    assert!(!has_label(&h, &error));
}

#[test]
fn a_running_account_asks_before_verifying() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    let question = i18n::t("accounts.confirm_verify_running", &[("name", "carol")]);
    let confirm = tr("dialog.confirm_title");

    verified(&mut h, Err(VerifyError::Running));
    assert!(has_label(&h, &question));
    click_in_dialog(&mut h, &confirm, &tr("button.cancel"));
    assert!(!has_label(&h, &question));
    assert_eq!(verifications(&h).len(), 1);
    assert!(dialog_open(&h, &tr("accounts.new_title")));
    assert!(commits(&h).is_empty());

    click_in_dialog(&mut h, &tr("accounts.new_title"), &tr("button.save"));
    verified(&mut h, Err(VerifyError::Running));
    click_in_dialog(&mut h, &confirm, &tr("button.continue"));
    let sent = verifications(&h);
    assert_eq!(sent.len(), 3);
    assert_eq!(
        (sent[2].1.as_str(), sent[2].2.as_str(), sent[2].3),
        ("carol", "s3cret", true)
    );
}

#[test]
fn a_launching_account_asks_first_without_a_background_check() {
    let mut h = open(&readable_accounts(), FakeEnv::default());
    launch_status(&mut h, "a", LaunchStatus::LoggingIn);
    click_nth(&mut h, &tr("button.edit"), 0);
    replace_text(&mut h, &tr("accounts.field_name"), "alice2");
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    let question = i18n::t("accounts.confirm_verify_running", &[("name", "alice2")]);
    assert!(has_label(&h, &question));
    assert!(verifications(&h).is_empty());

    click_in_dialog(&mut h, &tr("dialog.confirm_title"), &tr("button.continue"));
    let sent = verifications(&h);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        (sent[0].1.as_str(), sent[0].2.as_str(), sent[0].3),
        ("alice2", "old", true)
    );
}

#[test]
fn editing_the_name_verifies_with_the_saved_password() {
    let mut h = open(&readable_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    replace_text(&mut h, &tr("accounts.field_name"), "alice2");
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    let sent: Vec<_> = verifications(&h)
        .into_iter()
        .map(|(_, name, password, confirmed)| (name, password, confirmed))
        .collect();
    assert_eq!(sent, [("alice2".to_owned(), "old".to_owned(), false)]);
    assert_eq!(*h.state().env.verified_ids.borrow(), ["a"]);
}

#[test]
fn editing_without_a_password_keeps_the_old_one() {
    let accounts = readable_accounts();
    let mut h = open(&accounts, FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    replace_text(&mut h, &tr("accounts.field_name"), "alice2");
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    verified(&mut h, Ok(AccountKind::Official));
    let saved = stored(&commits(&h)[0]);
    assert_eq!(saved[0].name, "alice2");
    assert_eq!(saved[0].password_dpapi, accounts[0].password_dpapi);
}

#[test]
fn an_unreadable_saved_password_asks_for_a_new_one() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    replace_text(&mut h, &tr("accounts.field_name"), "alice2");
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    let error = tr("accounts.password_unreadable");
    assert_eq!(text_sections(&h, &error)[0].1, theme::ERROR);
    assert!(verifications(&h).is_empty());
    assert!(dialog_open(&h, &tr("accounts.edit_title")));
}

#[test]
fn saving_without_changes_closes_without_verifying() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    assert!(!dialog_open(&h, &tr("accounts.edit_title")));
    assert!(verifications(&h).is_empty());
}

#[test]
fn an_unchanged_save_keeps_a_platform_corrected_meanwhile() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.edit"), 0);
    launch_status(
        &mut h,
        "a",
        LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam)),
    );
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    assert!(!dialog_open(&h, &tr("accounts.edit_title")));
    assert!(commits(&h).is_empty());
    assert!(has_label(
        &h,
        &card_label("alice", &[tr("accounts.kind_steam")])
    ));
    assert!(has_label(&h, &tr("launch.kind_corrected")));
}

#[test]
fn a_result_after_a_confirmed_retry_is_cancelled_is_discarded() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    verified(&mut h, Err(VerifyError::Running));
    click_in_dialog(&mut h, &tr("dialog.confirm_title"), &tr("button.continue"));
    assert_eq!(verifications(&h).len(), 2);
    click_in_dialog(&mut h, &tr("accounts.new_title"), &tr("button.cancel"));
    verified(&mut h, Ok(AccountKind::Official));
    assert!(commits(&h).is_empty());
}

#[test]
fn a_result_after_escape_is_discarded() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    h.key_press(egui::Key::Escape);
    run(&mut h);
    assert!(!dialog_open(&h, &tr("accounts.new_title")));
    verified(&mut h, Ok(AccountKind::Official));
    assert!(commits(&h).is_empty());
}

#[test]
fn a_late_result_after_cancel_is_discarded() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    save_new_carol(&mut h);
    click_in_dialog(&mut h, &tr("accounts.new_title"), &tr("button.cancel"));
    assert!(!dialog_open(&h, &tr("accounts.new_title")));
    verified(&mut h, Ok(AccountKind::Official));
    assert!(commits(&h).is_empty());

    // 重新打開的對話框也不能收下前一個對話框的結果
    save_new_carol(&mut h);
    click_in_dialog(&mut h, &tr("accounts.new_title"), &tr("button.cancel"));
    click(&mut h, Role::Button, &tr("button.add_account"));
    verified(&mut h, Ok(AccountKind::Official));
    assert!(commits(&h).is_empty());
    assert!(dialog_open(&h, &tr("accounts.new_title")));
}

fn text_edit_states(h: &Harness<State>) -> usize {
    h.ctx.data(|d| d.count::<TextEditState>())
}

#[test]
fn password_edit_state_is_cleared_when_the_dialog_goes_away() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click(&mut h, Role::Button, &tr("button.add_account"));
    replace_text(&mut h, &tr("accounts.field_password"), "s3cret");
    let shown = text_edit_states(&h);
    h.key_press(egui::Key::Escape);
    run(&mut h);
    assert_eq!(text_edit_states(&h), shown - 1);

    click(&mut h, Role::Button, &tr("button.add_account"));
    replace_text(&mut h, &tr("accounts.field_password"), "s3cret");
    let shown = text_edit_states(&h);
    h.state_mut().win = SettingsWindow::new(&Config::new());
    assert_eq!(text_edit_states(&h), shown - 1);
}

#[test]
fn running_account_shows_badge_and_disables_open() {
    let env = FakeEnv {
        running: vec!["ALICE".into()],
        ..FakeEnv::default()
    };
    let h = open(&two_accounts(), env);
    let running = [tr("accounts.kind_official"), tr("accounts.running")];
    assert!(has_label(&h, &card_label("alice", &running)));
    assert!(has_label(
        &h,
        &card_label("bob", &[tr("accounts.kind_steam")])
    ));
    assert!(launch_disabled(&h, 0));
    assert!(!launch_disabled(&h, 1));
}

#[test]
fn entering_the_page_detects_in_the_background() {
    let mut h = open_pending(&[], FakeEnv::default());
    assert_eq!(h.state().env.install_detections.get(), 1);
    assert_eq!(h.state().env.running_scans.get(), 1);
    assert!(has_label(&h, &tr("accounts.detecting")));
    assert!(!has_label(&h, &tr("accounts.install_none")));
    run(&mut h);
    assert_eq!(
        h.state().env.install_detections.get(),
        1,
        "one detection in flight"
    );
    assert_eq!(h.state().env.running_scans.get(), 1, "one scan in flight");

    let installs = vec![Install {
        source: InstallSource::Official,
        root: r"D:\Games\Wizard101".into(),
    }];
    apply(&mut h, SettingsEvent::InstallsDetected { installs });
    assert!(!has_label(&h, &tr("accounts.detecting")));
    let line = i18n::t(
        "accounts.install_official",
        &[("path", r"D:\Games\Wizard101")],
    );
    assert!(has_label(&h, &line));
}

#[test]
fn install_card_shows_patch_status_under_its_path() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    let (steam, official) = (r"D:\Steam\Wizard101", r"D:\Games\Wizard101");
    let installs = vec![
        Install {
            source: InstallSource::Steam,
            root: steam.into(),
        },
        Install {
            source: InstallSource::Official,
            root: official.into(),
        },
    ];
    apply(&mut h, SettingsEvent::InstallsDetected { installs });
    let checking = PatchStatus::Checking {
        done: 2310,
        total: 3735,
    };
    let status = Some(checking.clone());
    let source = InstallSource::Steam;
    apply(&mut h, SettingsEvent::PatchStatus { source, status });
    let rect = |key: &str, path: &str| {
        let line = i18n::t(key, &[("path", path)]);
        h.get_by_label(&line).rect()
    };
    let steam_line = rect("accounts.install_steam", steam);
    let official_line = rect("accounts.install_official", official);
    let (text, color) = patch_card::status_text(&checking, None);
    let status = h.get_by_label(&text).rect();
    let bar = h.get_by_role(Role::ProgressIndicator).rect();
    assert!(steam_line.max.y <= bar.min.y, "{steam_line:?} {bar:?}");
    assert!(bar.max.y <= status.min.y, "{bar:?} {status:?}");
    assert!(
        status.max.y <= official_line.min.y,
        "{status:?} {official_line:?}"
    );
    assert_eq!(text_sections(&h, &text)[0].1, color);

    let status = None;
    apply(&mut h, SettingsEvent::PatchStatus { source, status });
    assert!(!has_label(&h, &text));
}

#[test]
fn logging_in_disables_launch_and_shows_the_status() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    assert!(!launch_disabled(&h, 1));
    launch_status(&mut h, "b", LaunchStatus::LoggingIn);
    assert!(launch_disabled(&h, 1));
    assert!(!launch_disabled(&h, 0));
    assert!(has_label(&h, &status_text(&LaunchStatus::LoggingIn)));
}

#[test]
fn rejected_login_shows_the_server_text_verbatim() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    let raw = "0xd: server says no".to_owned();
    let failed = LaunchStatus::Failed(Failure::Login(LoginError::Rejected { raw: raw.clone() }));
    launch_status(&mut h, "a", failed);
    assert!(has_label(&h, &raw));
    assert_eq!(text_sections(&h, &raw)[0].1, theme::ERROR);
    assert!(!launch_disabled(&h, 0));
}

#[test]
fn editing_an_account_clears_its_last_failure() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    let raw = "server says no".to_owned();
    let failed = LaunchStatus::Failed(Failure::Login(LoginError::Rejected { raw: raw.clone() }));
    launch_status(&mut h, "a", failed);
    click_nth(&mut h, &tr("button.edit"), 0);
    replace_text(&mut h, &tr("accounts.field_password"), "fixed");
    click_in_dialog(&mut h, &tr("accounts.edit_title"), &tr("button.save"));
    verified(&mut h, Ok(AccountKind::Official));
    assert!(!has_label(&h, &raw));
}

#[test]
fn launch_button_requests_that_account() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    click_nth(&mut h, &tr("button.launch"), 1);
    assert!(
        h.state()
            .actions
            .contains(&SettingsAction::LaunchAccounts(vec!["b".into()]))
    );
}

#[test]
fn picked_game_folder_must_be_a_valid_install() {
    let mut h = open(&[], FakeEnv::default());
    assert!(has_label(&h, &tr("accounts.install_none")));

    let invalid = tempfile::tempdir().unwrap();
    click(&mut h, Role::Button, &tr("button.change"));
    deliver_folder(&mut h, invalid.path());
    assert!(has_label(&h, &tr("accounts.invalid_folder")));
    assert!(!h.state().win.has_unsaved());

    let valid = fake_install();
    click(&mut h, Role::Button, &tr("button.change"));
    deliver_folder(&mut h, valid.path());
    assert!(!has_label(&h, &tr("accounts.invalid_folder")));
    let path = valid.path().display().to_string();
    assert!(has_label(
        &h,
        &i18n::t("accounts.install_official", &[("path", &path)])
    ));
}

#[test]
fn picking_a_valid_folder_commits_game_path() {
    let mut h = open(&[], FakeEnv::default());
    let valid = fake_install();
    click(&mut h, Role::Button, &tr("button.change"));
    deliver_folder(&mut h, valid.path());
    let path = valid.path().display().to_string();
    let committed = commits(&h);
    assert_eq!(committed.len(), 1);
    assert_eq!(
        committed[0].get("game_path"),
        Some(&serde_json::json!(path))
    );
    assert!(!h.state().win.has_unsaved());
}

fn auto_close_on(h: &Harness<State>) -> bool {
    let label = tr("accounts.auto_close");
    let switch = h.get_by_role_and_label(Role::Switch, &label);
    switch.accesskit_node().toggled() == Some(Toggled::True)
}

fn saved_cfg(h: &mut Harness<State>) -> Config {
    click(h, Role::Button, &tr("button.save"));
    h.state()
        .actions
        .iter()
        .find_map(|a| match a {
            SettingsAction::Save(cfg) => Some(cfg.clone()),
            _ => None,
        })
        .expect("saved")
}

#[test]
fn auto_close_switch_shows_the_saved_value_and_saves_with_the_window() {
    let mut cfg: Config = custom_cfg();
    set_launch_auto_close(&mut cfg, false);
    i18n::set_language(LANGUAGE);
    let mut h = window_harness(&cfg, FakeEnv::default(), egui::vec2(840.0, 660.0), LANGUAGE);
    h.state_mut().win.set_page(Page::Accounts);
    run(&mut h);
    assert!(!auto_close_on(&h));
    click(&mut h, Role::Switch, &tr("accounts.auto_close"));
    assert!(auto_close_on(&h));
    assert!(h.state().win.has_unsaved());
    assert_eq!(saved_cfg(&mut h)["launch_auto_close"], json!(true));
}

#[test]
fn auto_close_changed_in_the_launch_window_shows_without_unsaved_changes() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    assert!(auto_close_on(&h), "on when never set");
    apply(&mut h, SettingsEvent::LaunchAutoClose(false));
    assert!(!auto_close_on(&h));
    assert!(!h.state().win.has_unsaved());
    assert_eq!(saved_cfg(&mut h)["launch_auto_close"], json!(false));
}

#[test]
fn kind_correction_updates_the_badge_without_unsaved_changes() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    launch_status(
        &mut h,
        "a",
        LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam)),
    );
    assert!(has_label(
        &h,
        &card_label("alice", &[tr("accounts.kind_steam")])
    ));
    assert!(has_label(&h, &tr("launch.kind_corrected")));
    assert!(!h.state().win.has_unsaved());
    assert_eq!(stored(&saved_cfg(&mut h))[0].kind, AccountKind::Steam);
}
