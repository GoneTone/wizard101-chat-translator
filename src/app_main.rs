//! 主程式接線：翻譯端（翻譯器、快取、兩條翻譯池、範例）、收訊端（supervisor）、熱鍵與貼上、套用設定、關閉流程。

use std::collections::HashSet;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use image::RgbImage;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{FALSE, TRUE};
use windows_sys::Win32::System::Console::{CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows_sys::core::BOOL;

use crate::composer::paste::{TypingEnv, early_enter_guard, paste_clipboard, paste_interceptor};
use crate::config::glossaries;
use crate::config::services::resolve;
use crate::config::{
    Config, ServiceSlot, Settings, app_name, config_summary, default_config, py, save_config,
};
use crate::game::memory::{ProcessMemory, WinProcess};
use crate::game::process::{find_game_window, game_windows, window_exists};
use crate::i18n::{current_language, t};
use crate::input::dispatch::{
    ChatInputTracker, Foreground, on_hotkey, on_region_hotkey, region_hotkey_to_register,
    should_intercept_paste,
};
use crate::input::dispatcher::SharedDispatcher;
use crate::input::hook::KeyboardHook;
use crate::input::hotkeys::{Registration, register_hotkey};
use crate::launcher::Account;
use crate::launcher::accounts::{
    correct_kind, set_launch_auto_close, set_launch_selection, stored,
};
use crate::launcher::install::{detect_installs, installs_with};
use crate::launcher::launch::LaunchError;
use crate::launcher::orchestrate::{
    Failure, LaunchStatus, LoginSink, PatchGate, PatchSink, StatusSink, SystemDeps, launch_accounts,
};
use crate::launcher::running::running_accounts;
use crate::local::engine::RELEASES_API;
use crate::local::hf::HF_BASE;
use crate::local::server::RealLauncher;
use crate::local::{self, Endpoints, Local, LocalNotice, Notify};
use crate::logs::log;
use crate::reader::mem_reader::WizChatReader;
use crate::reader::message_log::{MessageLog, SharedWriter};
use crate::reader::run_loop::{LoopEnv, MessageIds, ReaderShared, reader_loop};
use crate::reader::status::StatusBoard;
use crate::reader::supervisor::{JOIN_TIMEOUT, supervise};
use crate::region::capture::{self, CaptureError, Frame};
use crate::region::pipeline::{RegionError, RegionPipeline, describe_error};
use crate::runtime::is_elevated;
use crate::runtime::self_update::relaunch_if_requested;
use crate::runtime::single_instance::InstanceLock;
use crate::translation::cache::{TranslationCache, fingerprint_of, translate_and_cache};
use crate::translation::context::{ClientContexts, ContextMap};
use crate::translation::errors::TranslateError;
use crate::translation::examples::{ExampleSet, ExampleStore};
use crate::translation::gate::ConcurrencyGate;
use crate::translation::pool::{ResultFn, TranslateFn, TranslationPool};
use crate::translation::translator::{ExampleCoordinator, Translator};
use crate::ui::events::{UiEvent, UiPoster};
use crate::ui::geometry::Rect;
use crate::ui::input_box::OutgoingRequest;
use crate::ui::region::flow::{CaptureKind, RegionCapturer, RegionDesktop, RegionRunner, Shot};
use crate::ui::region::selector;
use crate::ui::settings::launch_window::LaunchAction;
use crate::ui::win32::{cursor_pos, force_foreground, monitor_rect_at};
use crate::util::{Clock, join_until, lock, panic_message, read, write};

/// 啟動摘要：回報問題時第一眼掌握環境。
pub fn log_startup_summary(cfg: &Config) {
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    log(format!(
        "[app] startup; build={build}, elevated={}, active_language={}, {}",
        py::py_bool(is_elevated()),
        current_language(),
        config_summary(cfg)
    ));
}

/// 搶單一實例；已有一份在跑就喚起它的視窗並回 `None`（呼叫端應直接結束）。
pub fn claim_instance<L>(
    acquire: impl FnOnce() -> Option<L>,
    focus: impl FnOnce(&str) -> bool,
) -> Option<L> {
    let lock = acquire();
    if lock.is_none() {
        let focused = focus(&app_name());
        log(format!(
            "[app] another instance is already running (focused={}), exiting",
            py::py_bool(focused)
        ));
    }
    lock
}

/// 使用者拖過視窗／泡泡就立刻落地，不等按儲存。
pub fn save_field(settings: &RwLock<Config>, path: &Path, key: &str, value: Value, ui: &UiPoster) {
    let saved = edit_then_save(
        settings,
        key,
        |cfg| {
            cfg.insert(key.to_owned(), value);
        },
        |cfg| save_config(path, cfg),
    );
    report_save(ui, saved.is_ok());
}

/// 讓橫幅反映最近一次存設定的結果：失敗亮起提示，成功收起。
pub fn report_save(ui: &UiPoster, saved: bool) {
    ui.post(if saved {
        UiEvent::ConfigSaved
    } else {
        UiEvent::ConfigSaveFailed
    });
}

/// 寫鎖只包住修改：鍵盤 hook 每次 Ctrl+V 都要讀設定，存檔的 I/O 卡住它會被 Windows 拔掉。
fn edit_then_save(
    settings: &RwLock<Config>,
    key: &str,
    edit: impl FnOnce(&mut Config),
    save: impl FnOnce(&Config) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let cfg = {
        let mut cfg = write(settings);
        edit(&mut cfg);
        cfg.clone()
    };
    save(&cfg).inspect_err(|e| log(format!("[config] could not save {key} to config.json: {e}")))
}

/// 收訊那格目前生效的譯文快取指紋；`examples` 為已套用的範例（無則 `None`）。
pub fn incoming_fingerprint(cfg: &Config, examples: Option<&ExampleSet>) -> String {
    let incoming = resolve(cfg, ServiceSlot::Incoming);
    fingerprint_of(
        &incoming.provider,
        &incoming.model,
        &Settings::from_config(cfg).target_language,
        &incoming.base_url,
        &examples.map_or_else(|| "-".to_owned(), ExampleSet::digest),
    )
}

/// 翻譯端：三個用途各一個翻譯器、系統訊息譯文快取、兩條共用總量閘的翻譯池與範例協調器。
pub struct Translation {
    /// 收訊翻譯器（兩條池都用它）。
    pub incoming: Arc<Translator>,
    /// 發話翻譯器。
    pub outgoing: Arc<Translator>,
    /// 框選翻譯器。
    pub region: Arc<Translator>,
    /// 系統訊息譯文快取。
    pub cache: Arc<TranslationCache>,
    /// 玩家對話的翻譯池（吃上下文）。
    pub pool: Arc<TranslationPool>,
    /// 系統訊息的翻譯池（不吃上下文、走快取）。
    pub system_pool: Arc<TranslationPool>,
    /// 範例協調器。
    pub coordinator: Arc<ExampleCoordinator>,
    rt: Handle,
}

/// 背景預先連上翻譯端點，不擋呼叫端。
fn warm_up(rt: &Handle, translator: &Arc<Translator>) {
    let translator = Arc::clone(translator);
    rt.spawn(async move { translator.warm_up().await });
}

/// 建立翻譯端並為收訊與框選備妥範例；兩條池的結果都交給 `deliver(msg_id, text, failed)`。
pub fn build_translation(
    settings: &Arc<RwLock<Config>>,
    deliver: ResultFn,
    rt: &Handle,
    store: Arc<ExampleStore>,
    cache_path: PathBuf,
) -> Translation {
    let (incoming, outgoing, region, gate, fingerprint) = {
        let cfg = read(settings);
        let target = Settings::from_config(&cfg);
        let glossary = glossaries::active(&cfg);
        let make = |slot| {
            let tr = Translator::new(resolve(&cfg, slot), target.target_language.clone());
            tr.set_glossary(glossary.clone());
            tr
        };
        let incoming = make(ServiceSlot::Incoming);
        // 與磁碟上次存的指紋一致才不會被清掉
        let stored = store.get(&incoming.examples_fingerprint());
        let fingerprint = incoming_fingerprint(&cfg, stored.as_ref());
        (
            incoming,
            make(ServiceSlot::Outgoing),
            make(ServiceSlot::Region),
            Arc::new(ConcurrencyGate::new(target.max_parallel_translations)),
            fingerprint,
        )
    };
    let cache = Arc::new(TranslationCache::new(cache_path, fingerprint));
    cache.load();

    let on_applied = {
        let (settings, cache, incoming) = (
            Arc::clone(settings),
            Arc::clone(&cache),
            Arc::clone(&incoming),
        );
        // 背景生成時在 tokio worker 上執行；rebind 自帶鎖，故不必繞回 UI 執行緒
        move |tr: &Translator| {
            if std::ptr::eq(tr, Arc::as_ptr(&incoming)) {
                let cfg = read(&settings);
                cache.rebind(&incoming_fingerprint(&cfg, tr.examples().as_ref()));
            }
        }
    };
    let coordinator = ExampleCoordinator::new(store, rt.clone(), Arc::new(on_applied));

    let make_pool = |translate: TranslateFn| {
        let tr = Arc::clone(&incoming);
        Arc::new(TranslationPool::new(
            translate,
            Arc::clone(&deliver),
            Arc::clone(&gate),
            Arc::new(|| t("notice.translate_failed", &[])),
            Arc::new(move || tr.describe()),
            rt.clone(),
        ))
    };
    let pool = make_pool({
        let tr = Arc::clone(&incoming);
        Arc::new(move |line, context| {
            let tr = Arc::clone(&tr);
            Box::pin(async move { tr.translate_incoming(&line, &context).await })
        })
    });
    let system_pool = make_pool({
        let (tr, cache) = (Arc::clone(&incoming), Arc::clone(&cache));
        Arc::new(move |line, _context| {
            let (tr, cache) = (Arc::clone(&tr), Arc::clone(&cache));
            Box::pin(async move { translate_and_cache(&tr, &cache, &line).await })
        })
    });
    coordinator.ensure(&incoming);
    coordinator.ensure(&region);
    for translator in [&incoming, &outgoing, &region] {
        warm_up(rt, translator);
    }
    Translation {
        incoming,
        outgoing,
        region,
        cache,
        pool,
        system_pool,
        coordinator,
        rt: rt.clone(),
    }
}

/// 設定存檔後讓翻譯端跟上新設定；沒改到的那格原地不動。
///
/// 呼叫前必須先把 `cfg` 寫進共用的設定：`build_translation` 的範例套用回呼讀的是那份，否則晚到的範例會把快取綁回舊指紋。
pub fn reconfigure_translation(cfg: &Config, translation: &Translation) {
    let target = Settings::from_config(cfg);
    let glossary = glossaries::active(cfg);
    let mut rebuilt = false;
    let slots = [
        (ServiceSlot::Incoming, &translation.incoming),
        (ServiceSlot::Outgoing, &translation.outgoing),
        (ServiceSlot::Region, &translation.region),
    ];
    for (slot, translator) in slots {
        translator.set_glossary(glossary.clone());
        if translator.reconfigure(resolve(cfg, slot), target.target_language.clone()) {
            rebuilt = true;
            log(format!(
                "[translate] {} translator rebuilt: {}",
                slot.key(),
                translator.describe()
            ));
            if slot != ServiceSlot::Outgoing {
                translation.coordinator.ensure(translator);
            }
            warm_up(&translation.rt, translator);
        }
    }
    for pool in [&translation.pool, &translation.system_pool] {
        if rebuilt {
            pool.note_reconfigured();
        }
        pool.resize(target.max_parallel_translations);
    }
    // 只改框選那格不該波及收訊的快取
    translation.cache.rebind(&incoming_fingerprint(
        cfg,
        translation.incoming.examples().as_ref(),
    ));
}

/// 輸入端各元件共用的狀態。
pub struct InputWiring {
    /// 各遊戲視窗的聊天輸入框開關。
    pub tracker: Arc<ChatInputTracker>,
    /// 翻譯輸入框是否開著（熱鍵回呼讀）。
    pub box_open: Arc<AtomicBool>,
    /// 框選的選取畫面是否開著或正在為它擷取（`RegionFlow` 寫、框選熱鍵回呼讀）。
    pub selecting: Arc<AtomicBool>,
    /// 熱鍵回呼查前景用的入口；測試換成假的。
    pub foreground: fn() -> Foreground,
}

impl Default for InputWiring {
    fn default() -> Self {
        Self {
            tracker: Arc::default(),
            box_open: Arc::default(),
            selecting: Arc::default(),
            foreground: Foreground::real,
        }
    }
}

fn write_hotkey(settings: &RwLock<Config>, key: &str, used: String) {
    write(settings).insert(key.to_owned(), Value::String(used));
}

/// 設定裡的逐字鍵入間隔。
pub fn type_delay(cfg: &Config) -> Duration {
    Duration::from_secs_f64(
        cfg.get("type_delay")
            .and_then(Value::as_f64)
            .unwrap_or_default(),
    )
}

/// 熱鍵與貼上攔截器吞鍵後要補的遮罩鍵（延到分派器放鎖後才注入）。
pub fn hotkey_mask(typing: &TypingEnv) -> Arc<dyn Fn() + Send + Sync> {
    let inject = Arc::clone(&typing.inject);
    Arc::new(move || {
        let inject = Arc::clone(&inject);
        crate::input::hook::after_dispatch(move || inject.mask())
    })
}

/// 依序註冊輸入框熱鍵與框選熱鍵，實際生效的熱鍵寫回 `settings`（不存檔）。
///
/// 回傳（輸入框熱鍵，框選熱鍵）；框選熱鍵與輸入框熱鍵相同時不註冊、回 `None`。
pub fn register_hotkeys(
    settings: &Arc<RwLock<Config>>,
    ui: &UiPoster,
    dispatcher: &SharedDispatcher,
    wiring: &InputWiring,
    mask: Arc<dyn Fn() + Send + Sync>,
) -> (Registration, Option<Registration>) {
    let defaults = default_config();
    let fallback = |key: &str| defaults[key].as_str().unwrap_or_default().to_owned();

    let hotkey = read(settings)
        .get("hotkey")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let on_box_hotkey = {
        let (ui, open) = (ui.clone(), Arc::clone(&wiring.box_open));
        let foreground = wiring.foreground;
        Arc::new(move || on_hotkey(&foreground(), &open, &ui))
    };
    let (box_hotkey, used) = register_hotkey(
        dispatcher,
        &hotkey,
        on_box_hotkey,
        &fallback("hotkey"),
        Arc::clone(&mask),
    );
    write_hotkey(settings, "hotkey", used);

    let region = region_hotkey_to_register(&read(settings));
    let region = region.map(|region| {
        let (ui, selecting) = (ui.clone(), Arc::clone(&wiring.selecting));
        let foreground = wiring.foreground;
        let (registration, used) = register_hotkey(
            dispatcher,
            &region,
            Arc::new(move || on_region_hotkey(&foreground(), &selecting, &ui)),
            &fallback("region_hotkey"),
            mask,
        );
        write_hotkey(settings, "region_hotkey", used);
        registration
    });
    (box_hotkey, region)
}

/// 掛上 Ctrl+V 攔截器；每次都直接讀 `settings`，改設定不必重掛，所以只在啟動時掛一次。
///
/// 啟動時排在 [`register_hotkeys`] 之後（鍵入進行中它會吞掉 v）；儲存後重掛的熱鍵改排在它後面。
pub fn install_paste(
    settings: &Arc<RwLock<Config>>,
    dispatcher: &SharedDispatcher,
    wiring: &InputWiring,
    typing: Arc<TypingEnv>,
) {
    let mask = hotkey_mask(&typing);
    let should_intercept = {
        let (settings, foreground) = (Arc::clone(settings), wiring.foreground);
        move || should_intercept_paste(&read(&settings), &foreground())
    };
    let on_paste = {
        let (settings, tracker) = (Arc::clone(settings), Arc::clone(&wiring.tracker));
        let foreground = typing.foreground;
        move || {
            on_paste_hotkey(
                &settings,
                Arc::clone(&tracker),
                Arc::clone(&typing),
                foreground,
            );
        }
    };
    let paste = paste_interceptor(
        Box::new(should_intercept),
        Box::new(on_paste),
        Box::new(move || mask()),
    );
    lock(dispatcher).add_blocking(Box::new(paste));
}

/// 設定視窗按儲存：`new_cfg`（只含視窗管的鍵）併入共用設定、存檔、翻譯端跟上、兩把熱鍵重新註冊。
///
/// overlay 端接著跑 [`crate::ui::app::App::apply_settings`]；回傳實際生效的框選熱鍵，框選停用時為 `None`。
pub fn apply_settings(
    running: &mut Running,
    settings: &Arc<RwLock<Config>>,
    new_cfg: Config,
    ui: &UiPoster,
) -> Option<String> {
    // 只併入不取代：視窗開著時拖過的 overlay／泡泡位置不在 new_cfg 裡
    let cfg = {
        let mut cfg = write(settings);
        cfg.extend(new_cfg);
        cfg.clone()
    };
    let saved = save_config(&running.config_path, &cfg).inspect_err(|e| {
        log(format!(
            "[settings] could not save {}: {e}",
            running.config_path.display()
        ))
    });
    report_save(ui, saved.is_ok());
    reconfigure_translation(&cfg, &running.translation);
    if let Some(local) = &running.local {
        local.apply_config(&cfg);
    }
    // 新的先註冊再解除舊的：Registration 只能整個交出去 unregister
    let fresh = register_hotkeys(
        settings,
        ui,
        &running.dispatcher,
        &running.input,
        hotkey_mask(&running.typing),
    );
    let (old_box, old_region) = std::mem::replace(&mut running.hotkeys, fresh);
    old_box.unregister();
    if let Some(old_region) = old_region {
        old_region.unregister();
    }
    let cfg = read(settings);
    log(format!("[settings] applied; {}", config_summary(&cfg)));
    running
        .hotkeys
        .1
        .as_ref()
        .map(|_| cfg["region_hotkey"].as_str().unwrap_or_default().to_owned())
}

/// 攔到遊戲內的 Ctrl+V：記下當下的前景視窗，交給背景執行緒鍵入剪貼簿（回傳該執行緒）。
///
/// 那個客戶端的聊天輸入框開著時（包括貼上途中被打開）換行改空格，其他地方換行照打。
pub fn on_paste_hotkey(
    settings: &RwLock<Config>,
    tracker: Arc<ChatInputTracker>,
    typing: Arc<TypingEnv>,
    foreground: fn() -> isize,
) -> JoinHandle<()> {
    let hwnd = foreground();
    let delay = type_delay(&read(settings));
    std::thread::spawn(move || {
        paste_clipboard(&typing, hwnd, delay, || tracker.is_open(hwnd));
    })
}

/// 翻譯輸入框的 `translate`：在 tokio 上翻成發話語言，結果以 `UiEvent::OutgoingDone` 送回。
///
/// 上下文取譯文要打回的那個客戶端目前分頁的聊天；取消時只記 log、不送結果。
pub fn outgoing_translate(
    translator: Arc<Translator>,
    contexts: ContextMap,
    rt: Handle,
    ui: UiPoster,
) -> Box<dyn Fn(OutgoingRequest)> {
    Box::new(move |req| {
        let context = lock(&contexts)
            .get(&req.target)
            .map(|client| client.current().snapshot())
            .unwrap_or_default();
        let (tr, ui) = (Arc::clone(&translator), ui.clone());
        rt.spawn(async move {
            let chars = req.text.chars().count();
            // panic 時 OutgoingDone 不送，輸入框會一直停在翻譯中
            let outcome =
                AssertUnwindSafe(tr.translate_outgoing(&req.text, &context, Some(&req.cancel)))
                    .catch_unwind()
                    .await;
            let result = match outcome {
                Ok(Ok(translated)) => Ok(translated),
                Ok(Err(TranslateError::Cancelled)) => {
                    log(format!(
                        "[input] outgoing translation cancelled (chars={chars})"
                    ));
                    return;
                }
                Ok(Err(err)) => {
                    log(format!(
                        "[input] outgoing translation failed (chars={chars}, {}): {}: {err}",
                        tr.describe(),
                        err.kind()
                    ));
                    Err(t("input.failed", &[("error", &err.to_string())]))
                }
                Err(panic) => {
                    let message = panic_message(panic.as_ref());
                    log(format!(
                        "[input] outgoing translation panicked (chars={chars}, {}): {message}",
                        tr.describe()
                    ));
                    Err(t("input.failed", &[("error", &message)]))
                }
            };
            ui.post(UiEvent::OutgoingDone {
                session: req.session,
                result,
            });
        });
    })
}

/// 一鍵啟動的回呼（交給 [`crate::ui::app::App::set_on_launch`]）：勾選與自動關窗的變動存進 `path`，啟動在 `rt` 上跑、進度以 `UiEvent::LaunchStatus` 送回。
pub fn launch_actions(
    settings: Arc<RwLock<Config>>,
    path: PathBuf,
    rt: Handle,
    ui: UiPoster,
) -> impl FnMut(LaunchAction) {
    let in_flight = Arc::new(Mutex::new(HashSet::new()));
    let patch_gate = Arc::new(PatchGate::default());
    move |action| match action {
        LaunchAction::SelectionChanged(ids) => {
            let saved = edit_then_save(
                &settings,
                "launch_selection",
                |cfg| set_launch_selection(cfg, &ids),
                |cfg| save_config(&path, cfg),
            );
            report_save(&ui, saved.is_ok());
        }
        LaunchAction::AutoCloseChanged(on) => {
            let saved = edit_then_save(
                &settings,
                "launch_auto_close",
                |cfg| set_launch_auto_close(cfg, on),
                |cfg| save_config(&path, cfg),
            );
            report_save(&ui, saved.is_ok());
        }
        LaunchAction::Launch(ids) => {
            launch(&settings, &path, &rt, &ui, &in_flight, &patch_gate, &ids)
        }
        // App 自己開設定視窗
        LaunchAction::AddAccount => {}
    }
}

fn launch(
    settings: &Arc<RwLock<Config>>,
    path: &Path,
    rt: &Handle,
    ui: &UiPoster,
    in_flight: &Arc<Mutex<HashSet<String>>>,
    patch_gate: &Arc<PatchGate>,
    ids: &[String],
) {
    let (known, game_path) = {
        let cfg = read(settings);
        let game_path = cfg
            .get("game_path")
            .and_then(Value::as_str)
            .map(PathBuf::from);
        (stored(&cfg), game_path)
    };
    let mut accounts = Vec::new();
    for id in ids {
        match known.iter().find(|a| a.id == *id) {
            Some(account) => accounts.push(account.clone()),
            None => log(format!("[launch] unknown account id {id}; skipped")),
        }
    }
    let accounts = claim(in_flight, accounts);
    if accounts.is_empty() {
        return;
    }
    log(format!(
        "[launch] launch requested: accounts={}",
        accounts.len()
    ));
    let (in_flight, ui, handle) = (Arc::clone(in_flight), ui.clone(), rt.clone());
    let (settings, path) = (Arc::clone(settings), path.to_owned());
    let patch_gate = Arc::clone(patch_gate);
    rt.spawn(async move {
        // 偵測要探測各磁碟，不能卡住非同步執行緒
        let installs = tokio::task::spawn_blocking(move || {
            installs_with(detect_installs(), game_path.as_deref())
        })
        .await
        .unwrap_or_default();
        let deps = SystemDeps {
            installs,
            on_status: status_sink(ui.clone(), Arc::clone(&in_flight), settings, path),
            on_patch: patch_sink(ui.clone()),
            on_login: login_sink(ui.clone()),
            patch_gate,
        };
        let outcome = AssertUnwindSafe(launch_accounts(&accounts, &deps))
            .catch_unwind()
            .await;
        release(&in_flight, &accounts);
        match outcome {
            Ok(results) => {
                let count =
                    |f: fn(&LaunchStatus) -> bool| results.iter().filter(|(_, s)| f(s)).count();
                log(format!(
                    "[launch] launch finished: opened={} already_running={} failed={}",
                    count(|s| *s == LaunchStatus::Opened),
                    count(|s| *s == LaunchStatus::SkippedRunning),
                    count(|s| matches!(s, LaunchStatus::Failed(_)))
                ));
            }
            Err(panic) => {
                let message = panic_message(panic.as_ref());
                log(format!(
                    "[launch] launch panicked (accounts={}): {message}",
                    accounts.len()
                ));
                // 不送結果的話這些帳號會一直停在登入中、勾不回來
                for account in &accounts {
                    ui.post(UiEvent::LaunchStatus {
                        id: account.id.clone(),
                        status: LaunchStatus::Failed(Failure::Launch(LaunchError::Spawn(
                            message.clone(),
                        ))),
                    });
                }
            }
        }
        scan_running(&handle, &ui);
    });
}

/// 排除已在啟動中的帳號、其餘標成啟動中；重複啟動靠這裡擋。
fn claim(in_flight: &Mutex<HashSet<String>>, accounts: Vec<Account>) -> Vec<Account> {
    let mut busy = lock(in_flight);
    accounts
        .into_iter()
        .filter(|account| {
            let fresh = busy.insert(account.id.clone());
            if !fresh {
                log(format!(
                    "[launch] account {} is already launching; skipped",
                    account.id
                ));
            }
            fresh
        })
        .collect()
}

/// 進度送回 UI；帳號一有結果就放掉，同一批其他帳號還在跑時也能重開它。平台被更正的帳號先寫回設定再送結果。
fn status_sink(
    ui: UiPoster,
    in_flight: Arc<Mutex<HashSet<String>>>,
    settings: Arc<RwLock<Config>>,
    path: PathBuf,
) -> StatusSink {
    Box::new(move |id, status| {
        if let LaunchStatus::Failed(Failure::KindCorrected(kind)) = status {
            let saved = edit_then_save(
                &settings,
                "accounts",
                |cfg| {
                    correct_kind(cfg, id, *kind);
                },
                |cfg| save_config(&path, cfg),
            );
            log(format!(
                "[launch] account {id}: kind corrected to {kind:?}, saved={}",
                saved.is_ok()
            ));
            report_save(&ui, saved.is_ok());
        }
        if !status.in_progress() {
            lock(&in_flight).remove(id);
        }
        ui.post(UiEvent::LaunchStatus {
            id: id.to_owned(),
            status: status.clone(),
        });
    })
}

fn patch_sink(ui: UiPoster) -> PatchSink {
    Arc::new(move |source, status| {
        ui.post(UiEvent::PatchStatus {
            source,
            status: status.cloned(),
        })
    })
}

fn login_sink(ui: UiPoster) -> LoginSink {
    Box::new(move |refused| ui.post(UiEvent::LoginRefused(refused.map(str::to_owned))))
}

fn release(in_flight: &Mutex<HashSet<String>>, accounts: &[Account]) {
    let mut busy = lock(in_flight);
    for account in accounts {
        busy.remove(&account.id);
    }
}

/// 在背景掃描執行中的帳號，結果以 `UiEvent::RunningAccounts` 送回。
pub fn scan_running(rt: &Handle, ui: &UiPoster) {
    let ui = ui.clone();
    rt.spawn_blocking(move || ui.post(UiEvent::RunningAccounts(running_accounts())));
}

static CONSOLE_QUIT: OnceLock<UiPoster> = OnceLock::new();

/// 框選的 `RegionRunner`：在 tokio 上跑 `pipeline`，結果以 `UiEvent::RegionDone` 送回；撤銷時只記 log、不送結果。
pub fn region_runner(pipeline: RegionPipeline, rt: Handle, ui: UiPoster) -> Box<dyn RegionRunner> {
    Box::new(PipelineRunner {
        pipeline: Arc::new(pipeline),
        rt,
        ui,
    })
}

struct PipelineRunner {
    pipeline: Arc<RegionPipeline>,
    rt: Handle,
    ui: UiPoster,
}

impl RegionRunner for PipelineRunner {
    fn run(&self, png: Vec<u8>, rect: Rect, session: u64, cancel: CancellationToken) {
        let (pipeline, ui) = (Arc::clone(&self.pipeline), self.ui.clone());
        self.rt.spawn(async move {
            let outcome = AssertUnwindSafe(pipeline.run(png, rect, &cancel))
                .catch_unwind()
                .await
                .unwrap_or_else(|panic| {
                    Err(RegionError::Unexpected(panic_message(panic.as_ref())))
                });
            let result = match outcome {
                Ok(result) => Ok(result),
                Err(RegionError::Translate(TranslateError::Cancelled)) => {
                    log(format!("[region] request cancelled (session={session})"));
                    return;
                }
                Err(err) => {
                    match &err {
                        // OCR 不可用已在 ocr.rs 記過
                        RegionError::Ocr(_) => {}
                        RegionError::Translate(e) => log(format!(
                            "[region] translate failed (rect={rect:?}, {}): {}: {e}",
                            pipeline.describe(),
                            e.kind()
                        )),
                        RegionError::Unexpected(message) => log(format!(
                            "[region] unexpected failure (rect={rect:?}): {message}"
                        )),
                    }
                    Err(describe_error(&err))
                }
            };
            ui.post(UiEvent::RegionDone { session, result });
        });
    }
}

/// 框選的 `RegionCapturer`：每次擷取開一條執行緒，結果以 `UiEvent::RegionCaptured` 送回。
pub fn region_capturer(ui: UiPoster) -> Box<dyn RegionCapturer> {
    Box::new(ThreadCapturer { ui })
}

struct ThreadCapturer {
    ui: UiPoster,
}

impl RegionCapturer for ThreadCapturer {
    fn capture(&self, id: u64, hwnd: isize, kind: CaptureKind) {
        let ui = self.ui.clone();
        let spawned = std::thread::Builder::new()
            .name("region-capture".into())
            .spawn(move || {
                let result = guarded(id, || {
                    shoot(
                        hwnd,
                        kind,
                        capture::capture_window,
                        monitor_rect_at,
                        capture::capture_screen,
                    )
                });
                ui.post(UiEvent::RegionCaptured { id, result });
            });
        if let Err(e) = spawned {
            log(format!(
                "[region] cannot spawn capture thread (id={id}, hwnd={hwnd:#x}): {e}"
            ));
            // 不送結果的話流程會一直停在等擷取
            self.ui.post(UiEvent::RegionCaptured {
                id,
                result: Err(CaptureError::Failed(e.to_string())),
            });
        }
    }
}

/// 拍遊戲畫面；開框時另拍 client 區中心所在的螢幕當暗化背景，兩張圖一併轉好。
fn shoot(
    hwnd: isize,
    kind: CaptureKind,
    grab: impl FnOnce(isize) -> Result<Frame, CaptureError>,
    monitor_at: impl FnOnce(i32, i32) -> Rect,
    screen: impl FnOnce(Rect) -> RgbImage,
) -> Result<Shot, CaptureError> {
    let frame = Arc::new(grab(hwnd)?);
    let selector = (kind == CaptureKind::Select).then(|| {
        let monitor = monitor_at(
            frame.client_origin.0 + frame.client_size.0 / 2,
            frame.client_origin.1 + frame.client_size.1 / 2,
        );
        (monitor, selector::images(&frame, &screen(monitor)))
    });
    Ok(Shot { frame, selector })
}

/// 擷取執行緒 panic 時轉成 `CaptureError::Failed`，流程才不會卡在等擷取。
fn guarded(id: u64, f: impl FnOnce() -> Result<Shot, CaptureError>) -> Result<Shot, CaptureError> {
    std::panic::catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        let message = panic_message(panic.as_ref());
        log(format!(
            "[region] capture thread panicked (id={id}): {message}"
        ));
        Err(CaptureError::Failed(message))
    })
}

/// 框選流程的正式桌面操作：Win32 的前景、列舉視窗與游標。
pub struct WinRegionDesktop;

impl RegionDesktop for WinRegionDesktop {
    fn foreground(&mut self, hwnd: isize) {
        force_foreground(hwnd);
    }

    fn find_game(&self) -> Option<isize> {
        find_game_window()
    }

    fn cursor(&self) -> (i32, i32) {
        cursor_pos()
    }
}

/// 主控台的 Ctrl+C 改投遞 `UiEvent::Quit`，走與 ✕ 相同的關閉流程；其他主控台事件照預設處理。
pub fn install_console_quit(ui: UiPoster) {
    if CONSOLE_QUIT.set(ui).is_err() {
        return;
    }
    // SAFETY: 回呼是 static 函式，程序存活期間都有效。
    if unsafe { SetConsoleCtrlHandler(Some(console_ctrl), TRUE) } == 0 {
        log(format!(
            "[app] cannot install console Ctrl+C handler: {}",
            std::io::Error::last_os_error()
        ));
    }
}

unsafe extern "system" fn console_ctrl(ctrl: u32) -> BOOL {
    static POSTED: AtomicBool = AtomicBool::new(false);
    match CONSOLE_QUIT.get() {
        Some(ui) if quit_on_ctrl_c(ctrl, ui, &POSTED) => TRUE,
        _ => FALSE,
    }
}

/// 第二次 Ctrl+C 回 false 交給預設處理（結束程序）：UI 卡住時才關得掉。
fn quit_on_ctrl_c(ctrl: u32, ui: &UiPoster, posted: &AtomicBool) -> bool {
    if ctrl != CTRL_C_EVENT {
        return false;
    }
    if posted.swap(true, Ordering::SeqCst) {
        log("[app] Ctrl+C received again; terminating without the normal shutdown");
        return false;
    }
    log("[app] Ctrl+C received; closing via the normal shutdown");
    ui.post(UiEvent::Quit);
    true
}

/// `build_app` 接好線、關閉流程需要的執行期物件。
pub struct Running {
    /// 程式關閉的訊號。
    pub stop: CancellationToken,
    /// 翻譯端。
    pub translation: Translation,
    /// supervisor 執行緒（關閉時等它把每條收訊執行緒收完）；起不了時為 `None`。
    pub supervisor: Option<JoinHandle<()>>,
    /// 低階鍵盤 hook；裝不上時為 `None`。
    pub keyboard: Option<KeyboardHook>,
    /// 各客戶端（hwnd）的聊天上下文。
    pub contexts: ContextMap,
    /// 輸入端共用狀態。
    pub input: InputWiring,
    /// 譯文與貼上共用的鍵入環境。
    pub typing: Arc<TypingEnv>,
    /// 目前掛著的（輸入框熱鍵，框選熱鍵）；套用設定時換新。
    pub hotkeys: (Registration, Option<Registration>),
    /// 鍵盤 hook 的分派器（熱鍵與錄製器都掛在上面）。
    pub dispatcher: SharedDispatcher,
    /// 套用設定時寫入的設定檔。
    pub config_path: PathBuf,
    /// 本地模型 hub；測試不建時為 `None`。
    pub local: Option<Arc<Local>>,
    /// 單一實例鎖；關閉時先放掉才啟動新版，否則不會等鎖的舊版新程式搶不到鎖就直接結束。
    pub instance_lock: Option<InstanceLock>,
}

/// 正式的本地模型 hub：資料夾在 `app_dir`，連 Hugging Face 與 GitHub，通知轉成 UI 事件。
pub fn real_local(rt: &Handle, ui: &UiPoster) -> Arc<Local> {
    Local::new(
        crate::config::app_dir(),
        rt.clone(),
        Arc::new(RealLauncher),
        Endpoints {
            hf: HF_BASE.into(),
            releases: RELEASES_API.into(),
        },
        local_notify(ui),
    )
}

/// hub 的通知轉成 UI 事件：快照變了就重繪（設定視窗與精靈都靠它），載入中改橫幅。
pub fn local_notify(ui: &UiPoster) -> Notify {
    let ui = ui.clone();
    Arc::new(move |notice| {
        ui.post(match notice {
            LocalNotice::Changed => UiEvent::LocalChanged,
            LocalNotice::Loading(name) => UiEvent::LocalLoading(name),
        })
    })
}

/// 把 `hub` 裝成全程序共用的並開始（量硬體、套用設定）；精靈與主流程共用這一個，開任何視窗前呼叫。
pub fn install_local(hub: Arc<Local>, cfg: &Config) -> Arc<Local> {
    local::install(Arc::clone(&hub));
    hub.start(cfg);
    hub
}

/// 建構翻譯端、在 `dispatcher` 上註冊熱鍵與貼上攔截器、啟動 supervisor 執行緒；`messages` 是 messages.log 的串流，每個客戶端各建一個 `MessageLog` 共寫。
///
/// 鍵盤 hook 與本地模型 hub 由呼叫端先備妥（精靈也要用），`keyboard` 交給這裡、關閉時卸除。
pub fn build_app(
    settings: Arc<RwLock<Config>>,
    rt: &Handle,
    ui: UiPoster,
    messages: SharedWriter,
    dispatcher: SharedDispatcher,
    keyboard: Option<KeyboardHook>,
    local: Arc<Local>,
) -> Running {
    let deliver: ResultFn = {
        let ui = ui.clone();
        Arc::new(move |msg_id, translated, failed| {
            ui.post(UiEvent::UpdateMessage {
                msg_id,
                translated,
                failed,
            })
        })
    };
    let translation = build_translation(
        &settings,
        deliver,
        rt,
        Arc::new(ExampleStore::default()),
        crate::translation::cache::default_path(),
    );
    let input = InputWiring::default();
    let typing = {
        let d = Arc::clone(&dispatcher);
        // 複製出來立刻放鎖：鍵入時注入的按鍵會回到 hook，hook 要拿同一把鎖
        Arc::new(TypingEnv::real(Arc::new(move || {
            lock(&d).pressed().clone()
        })))
    };
    let hotkeys = register_hotkeys(&settings, &ui, &dispatcher, &input, hotkey_mask(&typing));
    install_paste(&settings, &dispatcher, &input, Arc::clone(&typing));
    lock(&dispatcher).add_blocking(Box::new(early_enter_guard()));
    let stop = CancellationToken::new();
    let board = Arc::new(StatusBoard::new(
        ui.clone(),
        Arc::clone(&translation.pool),
        Arc::clone(&translation.system_pool),
    ));
    let shared = Arc::new(ReaderShared {
        settings,
        ui,
        stop: stop.clone(),
        pool: Arc::clone(&translation.pool),
        system_pool: Arc::clone(&translation.system_pool),
        board: Arc::clone(&board),
        msg_ids: Arc::new(MessageIds::default()),
        cache: Arc::clone(&translation.cache),
        incoming: Arc::clone(&translation.incoming),
    });
    let contexts = ContextMap::default();
    let spawn_contexts = Arc::clone(&contexts);
    let spawn = move |hwnd: isize, slot: u32| {
        let mut reader = WizChatReader::new(
            hwnd,
            Box::new(|pid| Ok(Box::new(WinProcess::open(pid)?) as Box<dyn ProcessMemory>)),
        );
        reader.slot = slot;
        reader.stop = shared.stop.clone();
        reader.message_log = Some(Box::new(MessageLog::new(Arc::clone(&messages), slot)));
        let shared = Arc::clone(&shared);
        let client = Arc::new(ClientContexts::new());
        {
            // 已關掉的視窗不會再被查：新增前順手清掉，免得一直累積
            let mut map = lock(&spawn_contexts);
            map.retain(|&known, _| window_exists(known));
            map.insert(hwnd, Arc::clone(&client));
        }
        let name = format!("reader-{slot}");
        std::thread::Builder::new()
            .name(name.clone())
            .spawn(move || reader_loop(LoopEnv::default(), shared, hwnd, slot, reader, client))
            .inspect_err(|e| log(format!("[reader] cannot spawn {name}: {e}")))
            .ok()
    };
    let supervisor = {
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("reader-supervisor".into())
            .spawn(move || supervise(&stop, spawn, game_windows, &board, &Clock::default()))
            .inspect_err(|e| log(format!("[reader] cannot spawn reader-supervisor: {e}")))
            .ok()
    };
    Running {
        stop,
        translation,
        supervisor,
        keyboard,
        contexts,
        input,
        typing,
        hotkeys,
        dispatcher,
        config_path: crate::config::config_path(),
        local: Some(local),
        instance_lock: None,
    }
}

/// 等 supervisor 的上限：多 2 秒讓它自己的 `JOIN_TIMEOUT` 先跑完，「still alive」的診斷 log 才寫得出來。
pub const SUPERVISOR_JOIN_BUDGET: Duration = JOIN_TIMEOUT.saturating_add(Duration::from_secs(2));

/// 關閉流程本體（不退出程序）：設停止 → 關翻譯池（與本地模型） → 卸鍵盤 hook → 等 supervisor 收完 reader（最多 `join_budget`）→ 落盤快取。
pub fn shutdown_steps(
    stop: &CancellationToken,
    close_pools: impl FnOnce(),
    unhook_keyboard: impl FnOnce(),
    supervisor: Option<JoinHandle<()>>,
    join_budget: Duration,
    flush_cache: impl FnOnce(),
) {
    log("[app] shutting down, waiting for readers to unhook");
    stop.cancel();
    close_pools();
    unhook_keyboard();
    if let Some(supervisor) = supervisor {
        let deadline = Instant::now() + join_budget;
        if !join_until(supervisor, deadline, &Clock::default()) {
            log(format!(
                "[app] reader supervisor still running after {:.1}s; continuing shutdown",
                join_budget.as_secs_f64()
            ));
        }
    }
    // 放在池與 reader 之後，飛行中的翻譯才有機會先寫完 put()
    flush_cache();
    log("[app] shutdown complete");
}

/// 關閉流程裡關翻譯池那一步：兩條翻譯池收工，所有本地模型的 llama-server 停掉。
pub fn close_translation(translation: &Translation, local: Option<&Local>) {
    translation.pool.shutdown();
    translation.system_pool.shutdown();
    if let Some(local) = local {
        local.shutdown();
    }
}

/// 乾淨關閉後直接結束程序：卡在 HTTP 請求的翻譯 task 不該把程序多留 60 秒。
pub fn shutdown(running: Running) -> ! {
    let Running {
        stop,
        translation,
        supervisor,
        keyboard,
        local,
        instance_lock,
        ..
    } = running;
    shutdown_steps(
        &stop,
        || close_translation(&translation, local.as_deref()),
        || {
            if let Some(hook) = keyboard {
                hook.uninstall();
            }
        },
        supervisor,
        SUPERVISOR_JOIN_BUDGET,
        || translation.cache.flush(),
    );
    drop(instance_lock);
    relaunch_if_requested();
    std::process::exit(0)
}

/// 跑 UI 直到結束（含 panic），之後一律走 `then`（關閉流程）。
///
/// winit 會把 UI 回呼裡的 panic 拋出 `run_native`；不攔下就跳過 unhook 與快取落盤。
pub fn run_ui_then(ui: impl FnOnce(), then: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(ui)).is_err() {
        log("[ui] overlay panicked; shutting down");
    }
    then();
}

/// messages.log 的串流；開不了檔時丟棄寫入（windowed 模式沒有主控台，不能讓它把程式帶掉）。
pub fn open_messages_log(path: &Path) -> SharedWriter {
    match crate::logs::open_session_log(path, chrono::Utc::now()) {
        Ok(file) => Arc::new(Mutex::new(crate::logs::TimestampedWriter::new(file))),
        Err(e) => {
            log(format!("[log] cannot open messages.log: {e}"));
            Arc::new(Mutex::new(std::io::sink())) as Arc<Mutex<dyn Write + Send>>
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::load_config;
    use crate::launcher::AccountKind;
    use crate::launcher::accounts::store;
    use windows_sys::Win32::System::Console::CTRL_BREAK_EVENT;

    use super::*;
    use crate::launcher::install::InstallSource;

    #[test]
    fn only_ctrl_c_posts_quit() {
        let (ui, rx) = UiPoster::for_test();
        let posted = AtomicBool::new(false);
        assert!(!quit_on_ctrl_c(CTRL_BREAK_EVENT, &ui, &posted));
        assert!(rx.try_recv().is_err());
        assert!(quit_on_ctrl_c(CTRL_C_EVENT, &ui, &posted));
        assert_eq!(rx.try_recv(), Ok(UiEvent::Quit));
    }

    #[test]
    fn second_ctrl_c_falls_through_to_default_termination() {
        let (ui, rx) = UiPoster::for_test();
        let posted = AtomicBool::new(false);
        assert!(quit_on_ctrl_c(CTRL_C_EVENT, &ui, &posted));
        assert!(!quit_on_ctrl_c(CTRL_C_EVENT, &ui, &posted));
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [UiEvent::Quit]);
    }

    fn shot_frame() -> Result<Frame, CaptureError> {
        Ok(Frame {
            image: RgbImage::new(4, 4),
            client_origin: (100, 200),
            client_size: (800, 600),
        })
    }

    #[test]
    fn shoot_for_a_selection_uses_the_monitor_under_the_client_centre() {
        let mut asked = None;
        let shot = shoot(
            0x1234,
            CaptureKind::Select,
            |_| shot_frame(),
            |x, y| {
                asked = Some((x, y));
                (0, 0, 1920, 1080)
            },
            |_| RgbImage::new(3, 2),
        )
        .unwrap();
        assert_eq!(asked, Some((500, 500)));
        let (monitor, images) = shot.selector.expect("selector images");
        assert_eq!(monitor, (0, 0, 1920, 1080));
        assert_eq!(images[0].size, [3, 2]);
    }

    #[test]
    fn shoot_for_a_recapture_skips_the_screen_and_monitor() {
        let shot = shoot(
            0x1234,
            CaptureKind::Recapture,
            |_| shot_frame(),
            |_, _| panic!("monitor_at called"),
            |_| panic!("screen called"),
        )
        .unwrap();
        assert!(shot.selector.is_none());
    }

    #[test]
    fn shoot_passes_a_grab_failure_through() {
        let result = shoot(
            0x1234,
            CaptureKind::Select,
            |_| Err(CaptureError::Failed("x".into())),
            |_, _| (0, 0, 1, 1),
            |_| panic!("screen called"),
        );
        assert_eq!(result, Err(CaptureError::Failed("x".into())));
    }

    #[test]
    fn a_panicking_capture_becomes_a_failure() {
        let mut result = None;
        let text = crate::logs::capture(|| result = Some(guarded(7, || panic!("boom"))));
        match result {
            Some(Err(CaptureError::Failed(m))) => assert!(m.contains("boom"), "{m}"),
            other => panic!("unexpected {other:?}"),
        }
        assert!(
            text.contains("[region] capture thread panicked (id=7): boom"),
            "{text}"
        );
    }

    fn accounts(ids: &[&str]) -> Vec<Account> {
        ids.iter()
            .map(|&id| Account {
                id: id.into(),
                name: id.into(),
                kind: crate::launcher::AccountKind::Official,
                password_dpapi: String::new(),
            })
            .collect()
    }

    #[test]
    fn an_account_already_launching_is_not_claimed_again() {
        let in_flight = Mutex::new(HashSet::new());
        assert_eq!(claim(&in_flight, accounts(&["a"])), accounts(&["a"]));
        assert_eq!(claim(&in_flight, accounts(&["a", "b"])), accounts(&["b"]));
        release(&in_flight, &accounts(&["a"]));
        assert_eq!(claim(&in_flight, accounts(&["a"])), accounts(&["a"]));
    }

    #[test]
    fn an_account_is_freed_as_soon_as_it_has_a_result() {
        let in_flight = Arc::new(Mutex::new(HashSet::new()));
        claim(&in_flight, accounts(&["a", "b"]));
        let (ui, rx) = UiPoster::for_test();
        let sink = status_sink(
            ui,
            Arc::clone(&in_flight),
            Arc::default(),
            PathBuf::from("unused.json"),
        );
        let waiting = LaunchStatus::Waiting(InstallSource::Official);
        sink("a", &waiting);
        assert!(
            claim(&in_flight, accounts(&["a"])).is_empty(),
            "still waiting for the install check"
        );
        sink("a", &LaunchStatus::LoggingIn);
        assert!(
            claim(&in_flight, accounts(&["a"])).is_empty(),
            "still logging in"
        );
        let failed = LaunchStatus::Failed(Failure::Password);
        sink("a", &failed);
        assert_eq!(claim(&in_flight, accounts(&["a"])), accounts(&["a"]));
        assert!(
            claim(&in_flight, accounts(&["b"])).is_empty(),
            "b untouched"
        );
        let posted: Vec<UiEvent> = rx.try_iter().collect();
        assert_eq!(
            posted,
            [
                UiEvent::LaunchStatus {
                    id: "a".into(),
                    status: waiting
                },
                UiEvent::LaunchStatus {
                    id: "a".into(),
                    status: LaunchStatus::LoggingIn
                },
                UiEvent::LaunchStatus {
                    id: "a".into(),
                    status: failed
                },
            ]
        );
    }

    #[test]
    fn a_kind_correction_is_saved_before_the_status_is_posted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let settings = Arc::new(RwLock::new(Config::new()));
        store(&mut write(&settings), &accounts(&["a"]));
        let (ui, rx) = UiPoster::for_test();
        let sink = status_sink(ui, Arc::default(), Arc::clone(&settings), path.clone());
        let status = LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam));
        sink("a", &status);
        assert_eq!(stored(&read(&settings))[0].kind, AccountKind::Steam);
        assert_eq!(stored(&load_config(&path))[0].kind, AccountKind::Steam);
        let posted: Vec<UiEvent> = rx.try_iter().collect();
        assert_eq!(
            posted,
            [
                UiEvent::ConfigSaved,
                UiEvent::LaunchStatus {
                    id: "a".into(),
                    status
                },
            ]
        );
    }

    #[test]
    fn save_field_releases_the_settings_lock_before_saving() {
        let settings = RwLock::new(Config::new());
        let saved = edit_then_save(
            &settings,
            "k",
            |cfg| {
                cfg.insert("k".into(), Value::from(1));
            },
            |cfg| {
                assert!(settings.try_write().is_ok(), "lock held during save");
                assert_eq!(cfg["k"], 1);
                Ok(())
            },
        );
        assert!(saved.is_ok());
        assert_eq!(read(&settings)["k"], 1);
    }
}
