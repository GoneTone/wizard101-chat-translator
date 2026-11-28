//! 版面稽核：以離屏 wgpu 渲染設定視窗與首次設定精靈的各畫面與狀態，存成 PNG 供人工比對設計稿（不開視窗、不碰桌面）。
//!
//! 執行：`LAYOUT_AUDIT_DIR=<資料夾> cargo test --test layout_audit -- --ignored`；PNG 不進版控。
//!
//! 會切換全域介面語言，獨立成一個測試執行檔，不放進 `tests/it`。

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::accesskit::Role;
use eframe::egui::{self, Key, Ui, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::{Value, json};

use common::kittest::{click, click_nth, themed_harness_with, tr};
use common::settings_env::FakeEnv;
use common::wizard::{self as wiz, State as WizardState, cfg_with, filled};
use wizard101_chat_translator::config::Config;
use wizard101_chat_translator::i18n;
use wizard101_chat_translator::launcher::accounts::store;
use wizard101_chat_translator::launcher::install::{Install, InstallSource};
use wizard101_chat_translator::launcher::login::LoginError;
use wizard101_chat_translator::launcher::orchestrate::{Failure, LaunchStatus};
use wizard101_chat_translator::launcher::patch::{PatchFailure, PatchStatus};
use wizard101_chat_translator::launcher::{Account, AccountKind};
use wizard101_chat_translator::runtime::updater::Release;
use wizard101_chat_translator::translation::clients::ModelInfo;
use wizard101_chat_translator::translation::errors::TranslateError;
use wizard101_chat_translator::translation::translator::TestOutcome;
use wizard101_chat_translator::ui::settings::env::{SettingsEvent, VerifyError};
use wizard101_chat_translator::ui::settings::launch_list::LaunchList;
use wizard101_chat_translator::ui::settings::launch_window;
use wizard101_chat_translator::ui::settings::patch_card::PatchBoard;
use wizard101_chat_translator::ui::settings::theme;
use wizard101_chat_translator::ui::settings::window::{Page, SettingsWindow};
use wizard101_chat_translator::ui::settings::wizard::Wizard;

const PROVIDERS: [&str; 4] = ["claude", "openai", "gemini", "custom"];

fn out_dir() -> PathBuf {
    let dir = PathBuf::from(
        std::env::var_os("LAYOUT_AUDIT_DIR").expect("set LAYOUT_AUDIT_DIR to the output folder"),
    );
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn save<S>(h: &mut Harness<'_, S>, name: &str) {
    h.run_steps(3);
    let image = h.render().expect("offscreen render");
    image.save(out_dir().join(format!("{name}.png"))).unwrap();
}

struct Settings {
    win: SettingsWindow,
    env: FakeEnv,
}

/// 設定視窗，字型與語言都依 `language`。
fn settings(cfg: &Config, language: &'static str, size: Vec2) -> Harness<'static, Settings> {
    i18n::set_language(language);
    let state = Settings {
        win: SettingsWindow::new(cfg),
        env: FakeEnv {
            cache: Some(3),
            ..FakeEnv::default()
        },
    };
    themed_harness_with(
        Harness::builder().wgpu(),
        size,
        language,
        |ui: &mut Ui, s: &mut Settings| {
            paint_window_bg(ui);
            let _ = s.win.ui(ui, &s.env);
        },
        state,
    )
}

fn all_providers() -> Config {
    let mut services: Vec<Value> = Vec::new();
    for provider in PROVIDERS {
        let service = filled(provider, &services);
        services.push(service);
    }
    let default = services[0].clone();
    cfg_with(services, Some(&default))
}

fn page_name(page: Page) -> &'static str {
    match page {
        Page::Basic => "basic",
        Page::Services => "services",
        Page::LocalModels => "local_models",
        Page::Glossaries => "glossaries",
        Page::Accounts => "accounts",
        Page::Advanced => "advanced",
        Page::About => "about",
    }
}

fn settings_pages(language: &'static str, size: Vec2, tag: &str) {
    for page in [
        Page::Basic,
        Page::Services,
        Page::LocalModels,
        Page::Glossaries,
        Page::Accounts,
        Page::Advanced,
        Page::About,
    ] {
        let mut h = settings(&all_providers(), language, size);
        h.state_mut().win.set_page(page);
        save(&mut h, &format!("settings_{tag}_{}", page_name(page)));
    }
}

/// 服務分頁打開第 `index` 張卡片的編輯對話框。
fn service_form(index: usize) -> Harness<'static, Settings> {
    let mut h = settings(&all_providers(), "zh-TW", theme::SETTINGS_SIZE);
    h.state_mut().win.set_page(Page::Services);
    h.run_steps(3);
    click_nth(&mut h, &tr("button.edit"), index);
    h.run_steps(3);
    h
}

fn last_test_round(h: &Harness<'_, Settings>) -> u64 {
    h.state().env.tests.borrow().last().expect("test started").0
}

fn service_states() {
    for (index, provider) in PROVIDERS.iter().enumerate() {
        let mut h = service_form(index);
        save(&mut h, &format!("service_form_{provider}"));
    }

    let mut h = service_form(0);
    click(&mut h, Role::Button, &tr("button.test"));
    let round = last_test_round(&h);
    h.state_mut().win.apply(&SettingsEvent::TestDone {
        round,
        result: Ok(TestOutcome {
            translated: "你好，今天要一起去打王嗎？".into(),
            elapsed: Duration::from_millis(1250),
            load: None,
        }),
    });
    save(&mut h, "service_form_test_passed");

    let mut h = service_form(0);
    click(&mut h, Role::Button, &tr("button.test"));
    let round = last_test_round(&h);
    h.state_mut().win.apply(&SettingsEvent::TestDone {
        round,
        result: Err(TranslateError::Config {
            status: Some(401),
            detail: "invalid x-api-key, see https://docs.anthropic.com/en/api/errors".into(),
        }),
    });
    save(&mut h, "service_form_test_failed");

    // 開表單就自動讀模型清單，直接回覆那一輪
    let mut h = service_form(0);
    let round = h
        .state()
        .env
        .lists
        .borrow()
        .last()
        .expect("models requested")
        .0;
    let models = [
        "claude-3-5-haiku-latest",
        "claude-haiku-4-5",
        "claude-haiku-4-5-20251001",
        "claude-sonnet-4-5",
        "claude-opus-4-1",
    ];
    h.state_mut().win.apply(&SettingsEvent::ModelsDone {
        round,
        result: Ok(models.map(ModelInfo::bare).to_vec()),
    });
    h.run_steps(3);
    save(&mut h, "service_form_models_fetched");
    let model = tr("field.model");
    h.get_by_role_and_label(Role::TextInput, &model).click();
    h.run_steps(3);
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::A);
    h.key_press(Key::Backspace);
    h.event(egui::Event::Text("haiku".into()));
    save(&mut h, "service_form_models_filtered");

    let mut h = service_form(0);
    click(&mut h, Role::Button, &tr("button.change"));
    save(&mut h, "service_provider_picker");

    let mut h = settings(&all_providers(), "zh-TW", theme::SETTINGS_SIZE);
    h.state_mut().win.set_page(Page::Services);
    h.run_steps(3);
    click_nth(&mut h, &tr("button.delete"), 1);
    save(&mut h, "service_delete_confirm");
}

fn basic_states() {
    let mut h = settings(&all_providers(), "zh-TW", theme::SETTINGS_SIZE);
    click_nth(&mut h, &tr("button.change"), 0);
    save(&mut h, "settings_hotkey_recording");

    let mut cfg = all_providers();
    cfg.insert("region_hotkey".into(), json!("ctrl+space"));
    cfg.insert("target_language".into(), json!(""));
    let mut h = settings(&cfg, "zh-TW", theme::SETTINGS_SIZE);
    click(&mut h, Role::Button, &tr("button.save"));
    save(&mut h, "settings_save_blocked");
}

fn update_states() {
    let results: [(&str, Result<Vec<Release>, String>); 3] = [
        ("latest", Ok(vec![])),
        (
            "failed",
            Err("HTTP 403: API rate limit exceeded for 203.0.113.7".into()),
        ),
        (
            "available",
            Ok(vec![Release {
                version: "0.7.0".into(),
                url: "https://github.com/GoneTone/wizard101-chat-translator/releases/latest".into(),
                ..Default::default()
            }]),
        ),
    ];
    for (name, result) in results {
        let mut h = settings(&all_providers(), "zh-TW", theme::SETTINGS_SIZE);
        h.state_mut().win.set_page(Page::About);
        h.run_steps(3);
        click(&mut h, Role::Button, &tr("button.check_update"));
        let round = *h.state().env.checks.borrow().last().unwrap();
        h.state_mut()
            .win
            .apply(&SettingsEvent::UpdateChecked { round, result });
        save(&mut h, &format!("about_update_{name}"));
    }
}

/// 精靈，字型與語言都依 `language`。
fn wizard(cfg: Config, language: &'static str, size: Vec2) -> Harness<'static, WizardState> {
    i18n::set_language(language);
    let state = WizardState {
        wizard: Wizard::new(cfg),
        env: FakeEnv::default(),
        actions: Vec::new(),
    };
    themed_harness_with(
        Harness::builder().wgpu(),
        size,
        language,
        |ui: &mut Ui, s: &mut WizardState| {
            paint_window_bg(ui);
            if let Some(action) = s.wizard.ui(ui, &s.env) {
                s.actions.push(action);
            }
        },
        state,
    )
}

/// 離屏渲染沒有視窗底色，先自己填。
fn paint_window_bg(ui: &Ui) {
    ui.painter()
        .rect_filled(ui.max_rect(), 0.0, theme::WINDOW_BG);
}

fn empty_cfg() -> Config {
    cfg_with(Vec::new(), None)
}

fn wizard_states(language: &'static str, tag: &str) {
    let mut h = wizard(empty_cfg(), language, theme::WIZARD_SIZE);
    save(&mut h, &format!("wizard_{tag}_1_language"));
    wiz::next(&mut h);
    save(&mut h, &format!("wizard_{tag}_2a_providers"));
    wiz::pick_provider(&mut h, "provider.claude");
    save(&mut h, &format!("wizard_{tag}_2b_form"));
    wiz::type_into(&mut h, &tr("field.api_key"), "sk-ant-test");
    wiz::type_into(&mut h, &tr("field.model"), "claude-haiku-4-5");
    wiz::pass_test(&mut h);
    save(&mut h, &format!("wizard_{tag}_2b_passed"));
    wiz::next(&mut h);
    save(&mut h, &format!("wizard_{tag}_3_prefs"));
    wiz::record(&mut h, 1, "ctrl+space");
    click(&mut h, Role::Button, &tr("button.finish"));
    save(&mut h, &format!("wizard_{tag}_3_hotkeys_same"));
}

/// 帳號分頁：兩個安裝位置、兩個帳號（其中一個執行中），以及編輯對話框的名稱空白錯誤與新增對話框。
fn accounts_states(language: &'static str, size: Vec2, tag: &str) {
    let account = |id: &str, name: &str, kind| Account {
        id: id.into(),
        name: name.into(),
        kind,
        password_dpapi: "00".into(),
    };
    let mut cfg = all_providers();
    store(
        &mut cfg,
        &[
            account("a", "alice", AccountKind::Official),
            account(
                "b",
                "a_very_long_account_name_for_layout",
                AccountKind::Steam,
            ),
        ],
    );
    let mut h = settings(&cfg, language, size);
    h.state_mut().win.set_page(Page::Accounts);
    h.run_steps(1);
    {
        let win = &mut h.state_mut().win;
        win.apply(&SettingsEvent::RunningAccounts {
            names: vec!["alice".into()],
        });
        let installs = vec![
            Install {
                source: InstallSource::Steam,
                root: r"C:\Program Files (x86)\Steam\steamapps\common\Wizard101".into(),
            },
            Install {
                source: InstallSource::Official,
                root: r"C:\ProgramData\KingsIsle Entertainment\Wizard101".into(),
            },
        ];
        win.apply(&SettingsEvent::InstallsDetected { installs });
        let raw = "Your client is out of date (0xd)".to_owned();
        win.apply(&SettingsEvent::LaunchStatus {
            id: "b".into(),
            status: LaunchStatus::Failed(Failure::Login(LoginError::Rejected { raw })),
        });
    }
    save(&mut h, &format!("accounts_{tag}_list"));
    {
        let win = &mut h.state_mut().win;
        // 兩筆下載進度相隔超過取樣間隔，才量得到速度、畫出最寬的一行
        let now = Instant::now();
        for (secs, done) in [(0, 400 << 20), (2, 520 << 20)] {
            let status = Some(PatchStatus::Downloading {
                done,
                total: 3 << 30,
            });
            let at = now + Duration::from_secs(secs);
            win.set_patch_status(InstallSource::Official, status, at);
        }
        let checking = PatchStatus::Checking {
            done: 2310,
            total: 3735,
        };
        let at = now + Duration::from_secs(2);
        win.set_patch_status(InstallSource::Steam, Some(checking), at);
    }
    save(&mut h, &format!("accounts_{tag}_updating"));
    {
        let win = &mut h.state_mut().win;
        let patch = |source, status| SettingsEvent::PatchStatus { source, status };
        let outdated = PatchStatus::Failed(PatchFailure::SteamOutdated);
        win.apply(&patch(InstallSource::Steam, Some(outdated)));
        win.apply(&patch(InstallSource::Official, None));
        win.apply(&SettingsEvent::LaunchStatus {
            id: "b".into(),
            status: LaunchStatus::Failed(Failure::Patch),
        });
    }
    save(&mut h, &format!("accounts_{tag}_steam_outdated"));
    // 最小尺寸下〔編輯〕在可見範圍外：先捲過去畫一幀，點擊才落在按鈕的新位置
    let edit = tr("button.edit");
    let first = h
        .query_all_by_role_and_label(Role::Button, &edit)
        .min_by(|a, b| a.rect().top().total_cmp(&b.rect().top()))
        .expect("an edit button");
    first.scroll_to_me();
    h.run_steps(3);
    click_nth(&mut h, &edit, 0);
    h.get_by_label(&tr("accounts.field_name")).click();
    h.run_steps(3);
    h.key_press_modifiers(egui::Modifiers::COMMAND, Key::A);
    h.key_press(Key::Backspace);
    save(&mut h, &format!("accounts_{tag}_edit_blank"));
    h.key_press(Key::Escape);
    h.run_steps(3);
    click(&mut h, Role::Button, &tr("button.add_account"));
    save(&mut h, &format!("accounts_{tag}_new"));
    for (label, text) in [
        ("accounts.field_name", "carol"),
        ("accounts.field_password", "pw"),
    ] {
        h.get_by_label(&tr(label)).click();
        h.run_steps(3);
        h.event(egui::Event::Text(text.into()));
        h.run_steps(3);
    }
    let title = tr("accounts.new_title");
    let save_in_dialog = |h: &mut Harness<'_, Settings>| {
        h.get_by_role_and_label(Role::Dialog, &title)
            .get_by_role_and_label(Role::Button, &tr("button.save"))
            .click();
        h.run_steps(3);
    };
    save_in_dialog(&mut h);
    save(&mut h, &format!("accounts_{tag}_verifying"));
    let deliver = |h: &mut Harness<'_, Settings>, result| {
        let round = h.state().env.verifications.borrow().last().expect("sent").0;
        h.state_mut()
            .win
            .apply(&SettingsEvent::AccountVerified { round, result });
    };
    deliver(
        &mut h,
        Err(VerifyError::Login(LoginError::WrongCredentials)),
    );
    save(&mut h, &format!("accounts_{tag}_wrong_credentials"));
    save_in_dialog(&mut h);
    deliver(&mut h, Err(VerifyError::Running));
    save(&mut h, &format!("accounts_{tag}_confirm_running"));
}

/// 開啟遊戲帳號視窗：沒有帳號；執行中、登入中、開好、被拒（伺服器原文）各一的帳號清單；兩份安裝更新中；Steam 不是最新。
fn launch_states(language: &'static str, size: Vec2, tag: &str) {
    let account = |id: &str, name: &str, kind| Account {
        id: id.into(),
        name: name.into(),
        kind,
        password_dpapi: "00".into(),
    };
    let accounts = vec![
        account("a", "alice", AccountKind::Official),
        account(
            "b",
            "a_very_long_account_name_for_layout",
            AccountKind::Steam,
        ),
        account("c", "carol", AccountKind::Official),
        account("d", "dave", AccountKind::Steam),
        account("e", "erin", AccountKind::Official),
    ];
    for name in ["empty", "list", "updating", "steam_outdated"] {
        i18n::set_language(language);
        let accounts = if name == "empty" {
            Vec::new()
        } else {
            accounts.clone()
        };
        let mut list = LaunchList::new(accounts, &["c".into(), "d".into(), "e".into()]);
        list.set_running(vec!["alice".into()]);
        let mut patch = PatchBoard::default();
        let now = Instant::now();
        match name {
            "updating" => {
                list.set_status("c", LaunchStatus::Waiting(InstallSource::Official));
                list.set_status("d", LaunchStatus::Waiting(InstallSource::Steam));
                list.set_status("e", LaunchStatus::Waiting(InstallSource::Official));
                for (secs, done) in [(0, 400 << 20), (2, 520 << 20)] {
                    let status = Some(PatchStatus::Downloading {
                        done,
                        total: 3 << 30,
                    });
                    patch.apply(
                        InstallSource::Official,
                        status,
                        now + Duration::from_secs(secs),
                    );
                }
                let checking = PatchStatus::Checking {
                    done: 2310,
                    total: 3735,
                };
                patch.apply(InstallSource::Steam, Some(checking), now);
            }
            "steam_outdated" => {
                list.set_status("b", LaunchStatus::Failed(Failure::Patch));
                list.set_status("c", LaunchStatus::Opened);
                list.set_status("d", LaunchStatus::Failed(Failure::Patch));
                let outdated = PatchStatus::Failed(PatchFailure::SteamOutdated);
                patch.apply(InstallSource::Steam, Some(outdated), now);
                patch.apply(InstallSource::Official, Some(PatchStatus::Updated), now);
            }
            _ => {
                list.set_status("c", LaunchStatus::LoggingIn);
                list.set_status("d", LaunchStatus::Opened);
                let raw = "Your client is out of date (0xd)".to_owned();
                list.set_status(
                    "e",
                    LaunchStatus::Failed(Failure::Login(LoginError::Rejected { raw })),
                );
            }
        }
        let mut h = themed_harness_with(
            Harness::builder().wgpu(),
            size,
            language,
            |ui: &mut Ui, s: &mut (LaunchList, PatchBoard, bool)| {
                paint_window_bg(ui);
                let _ = launch_window::show(ui, &mut s.0, &s.1, &mut s.2);
            },
            (list, patch, true),
        );
        save(&mut h, &format!("launch_{tag}_{name}"));
    }
}

fn small_windows() {
    settings_pages("zh-TW", egui::vec2(640.0, 360.0), "small");
    let mut h = wizard(empty_cfg(), "zh-TW", egui::vec2(600.0, 380.0));
    save(&mut h, "wizard_small_1_language");
    wiz::next(&mut h);
    wiz::pick_provider(&mut h, "provider.custom");
    save(&mut h, "wizard_small_2b_form");
}

#[test]
#[ignore = "renders PNGs for a manual layout review; needs LAYOUT_AUDIT_DIR"]
fn render_every_settings_screen() {
    // 全域介面語言只有一份：所有畫面在同一個測試裡依序渲染
    settings_pages("zh-TW", theme::SETTINGS_SIZE, "zh-TW");
    settings_pages("en-US", theme::SETTINGS_SIZE, "en-US");
    basic_states();
    update_states();
    accounts_states("zh-TW", theme::SETTINGS_SIZE, "zh-TW");
    accounts_states("en-US", theme::SETTINGS_SIZE, "en-US");
    accounts_states("zh-TW", theme::SETTINGS_MIN_SIZE, "small_zh-TW");
    accounts_states("en-US", theme::SETTINGS_MIN_SIZE, "small_en-US");
    for language in ["zh-TW", "en-US"] {
        launch_states(language, theme::LAUNCH_SIZE, language);
        launch_states(
            language,
            theme::LAUNCH_MIN_SIZE,
            &format!("small_{language}"),
        );
    }
    service_states();
    wizard_states("zh-TW", "zh-TW");
    wizard_states("en-US", "en-US");
    small_windows();
}
