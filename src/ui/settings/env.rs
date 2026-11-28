//! 設定介面的耗時工作（測試連線、抓模型清單、檢查更新、錄熱鍵、選檔、選資料夾、掃描遊戲安裝與執行中帳號）與結果的輪次比對。
//!
//! 介面只透過 `SettingsEnv` 發起工作，結果以 `UiEvent::Settings` 回到 UI 執行緒；測試換成假的 env。

use std::os::windows::ffi::OsStrExt;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::FutureExt;
use tokio::runtime::Handle;
use tokio_util::sync::{CancellationToken, DropGuard};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_sys::w;
use zeroize::Zeroizing;

use crate::config::services::{LOCAL_PROVIDER, ServiceSpec};
use crate::input::dispatcher::SharedDispatcher;
use crate::input::recorder::{Recording, record};
use crate::launcher::accounts::AccountKind;
use crate::launcher::install::{self, Install, InstallSource};
use crate::launcher::login::{self, LoginError};
use crate::launcher::orchestrate::LaunchStatus;
use crate::launcher::patch::PatchStatus;
use crate::launcher::running;
use crate::local;
use crate::logs::log;
use crate::runtime::updater::{RELEASES_API, Release, check_for_update, update_client};
use crate::translation::cache::TranslationCache;
use crate::translation::clients::{LocalClient, ModelInfo, cancellable};
use crate::translation::errors::TranslateError;
use crate::translation::examples::ExampleStore;
use crate::translation::translator::{self, TestOutcome, Translator, test_translate};
use crate::ui::events::{UiEvent, UiPoster};
use crate::util::{lock, panic_message};

/// 設定介面要用的外部動作；耗時的在背景跑，結果以 `UiEvent::Settings` 投遞，帶著呼叫時給的 `round`。
pub trait SettingsEnv {
    /// 用 `spec` 實際翻一句測試文字（目標語言 `target`），完成後投遞 `TestDone`。
    ///
    /// 回傳的 guard 放掉就中斷測試（停止鈕、改欄位、表單關閉），被中斷的測試結果會被丟掉。
    fn test_connection(&self, round: u64, spec: ServiceSpec, target: String) -> DropGuard;
    /// 向端點取模型清單，完成後投遞 `ModelsDone`。
    fn list_models(&self, round: u64, spec: ServiceSpec);
    /// 手動檢查更新，完成後投遞 `UpdateChecked`。
    fn check_update(&self, round: u64);
    /// 開始錄熱鍵（先停掉前一次），第一次有鍵放開時投遞 `HotkeyRecorded`。
    fn record_hotkey(&self, round: u64);
    /// 停止錄製；收到 `HotkeyRecorded` 後也要呼叫，錄製器才會從分派器移除。
    fn cancel_recording(&self);
    /// 用檔案總管開啟資料夾。
    fn open_folder(&self, path: &Path);
    /// 有沒有譯文快取；沒有時關於頁不畫譯文快取那一列。
    fn has_cache(&self) -> bool;
    /// 清掉譯文快取，回傳清掉的筆數；刪不掉快取檔時回 `None`。
    fn clear_cache(&self) -> Option<usize>;
    /// 跳出開啟 JSON 檔的對話框，選完或取消後投遞 `GlossaryFilePicked`。
    fn pick_glossary_file(&self, round: u64);
    /// 跳出另存 JSON 檔的對話框（預設檔名 `file_name`），選完或取消後投遞 `GlossarySavePathPicked`。
    fn pick_glossary_save_path(&self, round: u64, file_name: String);
    /// 本地模型 hub 的目前快照；沒有 hub 時是預設值。
    fn local_snapshot(&self) -> crate::local::Snapshot;
    /// 送一個指令給本地模型 hub（背景執行）。
    fn local_command(&self, cmd: crate::local::Command);
    /// 在背景掃描執行中遊戲用戶端的帳號名，完成後投遞 `RunningAccounts`。
    fn scan_running_accounts(&self);
    /// 在背景偵測本機的遊戲安裝，完成後投遞 `InstallsDetected`。
    fn detect_installs(&self);
    /// 跳出選資料夾的對話框，選完或取消後投遞 `GameFolderPicked`。
    fn pick_game_folder(&self, round: u64);
    /// 在背景驗證帳號密碼並判斷帳號類型，完成後投遞 `AccountVerified`。
    ///
    /// `confirmed` 為 `false` 時先重新掃描執行中帳號，名稱在裡面就不登入、直接回 `VerifyError::Running`。
    fn verify_account(
        &self,
        round: u64,
        name: String,
        password: Zeroizing<String>,
        confirmed: bool,
    );
}

/// 帳號驗證沒能得出類型的原因。
#[derive(Debug, Clone, PartialEq)]
pub enum VerifyError {
    /// 這個帳號正在遊戲中，登入會把它踢下線。
    Running,
    /// 登入失敗。
    Login(LoginError),
}

/// log 用的驗證結果標籤；只含種類，不含伺服器原文或帳密。
fn outcome_label(result: &Result<AccountKind, VerifyError>) -> &'static str {
    match result {
        Ok(AccountKind::Official) => "Official",
        Ok(AccountKind::Steam) => "Steam",
        Err(VerifyError::Running) => "Running",
        Err(VerifyError::Login(LoginError::Connect(_))) => "Connect",
        Err(VerifyError::Login(LoginError::Rejected { .. })) => "Rejected",
        Err(VerifyError::Login(LoginError::PlatformMismatch)) => "PlatformMismatch",
        Err(VerifyError::Login(LoginError::WrongCredentials)) => "WrongCredentials",
        Err(VerifyError::Login(LoginError::Protocol(_))) => "Protocol",
    }
}

/// `names` 裡有沒有 `name`（不分 ASCII 大小寫）。
pub fn is_running(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// `SettingsEnv` 背景工作的結果。
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsEvent {
    /// 測試連線結束。
    TestDone {
        round: u64,
        result: Result<TestOutcome, TranslateError>,
    },
    /// 模型清單取回（或失敗）。
    ModelsDone {
        round: u64,
        result: Result<Vec<ModelInfo>, TranslateError>,
    },
    /// `Ok` 空清單是已是最新版；`Err` 是失敗原因。
    UpdateChecked {
        round: u64,
        result: Result<Vec<Release>, String>,
    },
    /// 錄到的熱鍵；`esc` 表示使用者取消。
    HotkeyRecorded { round: u64, combo: String },
    /// 匯入術語表選到的檔案；`None` 是取消。
    GlossaryFilePicked { round: u64, path: Option<PathBuf> },
    /// 匯出術語表選到的存檔位置；`None` 是取消。
    GlossarySavePathPicked { round: u64, path: Option<PathBuf> },
    /// 遊戲安裝位置選到的資料夾；`None` 是取消。
    GameFolderPicked { round: u64, path: Option<PathBuf> },
    /// 偵測到的遊戲安裝。
    InstallsDetected { installs: Vec<Install> },
    /// 執行中遊戲用戶端的帳號名。
    RunningAccounts { names: Vec<String> },
    /// 帳號驗證結束：成功帶回帳號類型。
    AccountVerified {
        round: u64,
        result: Result<AccountKind, VerifyError>,
    },
    /// 某帳號的開啟進度有變（不論從開啟遊戲帳號視窗還是設定頁開啟）。
    LaunchStatus { id: String, status: LaunchStatus },
    /// 某份安裝的更新狀態有變；`None` 是收起。
    PatchStatus {
        source: InstallSource,
        status: Option<PatchStatus>,
    },
    /// 開啟遊戲帳號視窗改了「開好後自動關閉」並已存檔。
    LaunchAutoClose(bool),
}

/// 正式環境的 `SettingsEnv`：工作丟到 tokio runtime，熱鍵錄製掛在鍵盤分派器上。
pub struct RealEnv {
    rt: Handle,
    ui: UiPoster,
    dispatcher: SharedDispatcher,
    cache: Option<Arc<TranslationCache>>,
    recording: Mutex<Option<Recording>>,
    /// 上一次測試連線在背景產生範例的取消鈕。
    examples: Mutex<Option<CancellationToken>>,
}

impl RealEnv {
    /// `cache` 為 `None` 時關於頁不提供清除譯文快取。
    pub fn new(
        rt: Handle,
        ui: UiPoster,
        dispatcher: SharedDispatcher,
        cache: Option<Arc<TranslationCache>>,
    ) -> Self {
        Self {
            rt,
            ui,
            dispatcher,
            cache,
            recording: Mutex::new(None),
            examples: Mutex::default(),
        }
    }

    /// 在背景跑 `work` 並投遞結果；panic 時改投 `on_panic` 做的失敗事件，按鈕才不會停在進行中。
    fn post_later(
        &self,
        work: impl Future<Output = SettingsEvent> + Send + 'static,
        on_panic: impl FnOnce(String) -> SettingsEvent + Send + 'static,
    ) {
        let ui = self.ui.clone();
        self.rt.spawn(async move {
            let event = match AssertUnwindSafe(work).catch_unwind().await {
                Ok(event) => event,
                Err(panic) => {
                    let message = panic_message(panic.as_ref());
                    log(format!("[settings] background task panicked: {message}"));
                    on_panic(message)
                }
            };
            ui.post(UiEvent::Settings(event));
        });
    }

    /// 在阻塞執行緒跑 `scan` 並投遞 `event` 包好的結果；panic 時改投預設值，畫面才不會一直停在偵測中。
    fn post_blocking<T: Default + Send + 'static>(
        &self,
        label: &'static str,
        scan: fn() -> T,
        event: fn(T) -> SettingsEvent,
    ) {
        let ui = self.ui.clone();
        self.rt.spawn_blocking(move || {
            let result = std::panic::catch_unwind(scan).unwrap_or_else(|panic| {
                let message = panic_message(panic.as_ref());
                log(format!("[settings] {label} panicked: {message}"));
                T::default()
            });
            ui.post(UiEvent::Settings(event(result)));
        });
    }
}

/// 測試連線的背景工作：本地模型先收掉其他臨時啟動的模型、量載入時間；翻譯成功後另開工作產生範例。
async fn run_test(
    spec: ServiceSpec,
    target: String,
    cancel: &CancellationToken,
    examples: CancellationToken,
) -> Result<TestOutcome, TranslateError> {
    let hub = (spec.provider == LOCAL_PROVIDER).then(local::get).flatten();
    if let Some(hub) = &hub {
        hub.release_unused(Some(&spec.model));
    }
    let tr = Translator::new(spec.clone(), target);
    let test = async {
        let load = match &hub {
            Some(_) => {
                LocalClient::new(&spec.model, spec.thinking)
                    .load(Some(cancel))
                    .await?
            }
            None => None,
        };
        test_translate(&tr, load).await
    };
    // 中斷只停翻譯請求：模型照樣載完（只改了思考開關時下次測試不必重載），要不要停模型由表單決定
    let result = cancellable(Some(cancel), test).await;
    match &result {
        Err(TranslateError::Cancelled) => log(format!(
            "[settings] test connection cancelled in the background (provider={}, model={})",
            spec.provider, spec.model
        )),
        Ok(_) => drop(tokio::spawn(async move {
            translator::examples_after_test(&tr, &ExampleStore::default(), &examples).await;
        })),
        Err(_) => {}
    }
    result
}

impl SettingsEnv for RealEnv {
    fn test_connection(&self, round: u64, spec: ServiceSpec, target: String) -> DropGuard {
        let cancel = CancellationToken::new();
        let examples = CancellationToken::new();
        // 前一次測試的模型不該在背景產生範例、跟這次測試搶 GPU
        if let Some(previous) = lock(&self.examples).replace(examples.clone()) {
            previous.cancel();
        }
        let token = cancel.clone();
        self.post_later(
            async move {
                let result = run_test(spec, target, &token, examples).await;
                SettingsEvent::TestDone { round, result }
            },
            move |message| SettingsEvent::TestDone {
                round,
                result: Err(TranslateError::Unexpected(message)),
            },
        );
        cancel.drop_guard()
    }

    fn list_models(&self, round: u64, spec: ServiceSpec) {
        self.post_later(
            async move {
                let result = translator::list_models(&spec).await;
                SettingsEvent::ModelsDone { round, result }
            },
            move |message| SettingsEvent::ModelsDone {
                round,
                result: Err(TranslateError::Unexpected(message)),
            },
        );
    }

    fn check_update(&self, round: u64) {
        self.post_later(
            async move {
                let result = check_for_update(
                    &update_client(RELEASES_API),
                    RELEASES_API,
                    env!("CARGO_PKG_VERSION"),
                )
                .await
                .map_err(|e| {
                    log(format!("[update] manual check failed: {e}"));
                    e.to_string()
                });
                SettingsEvent::UpdateChecked { round, result }
            },
            move |message| SettingsEvent::UpdateChecked {
                round,
                result: Err(message),
            },
        );
    }

    fn record_hotkey(&self, round: u64) {
        let mut slot = lock(&self.recording);
        // 先停掉前一次：它的 drop 會鎖分派器，只能在 UI 執行緒做
        drop(slot.take());
        let ui = self.ui.clone();
        let done = Box::new(move |combo| {
            ui.post(UiEvent::Settings(SettingsEvent::HotkeyRecorded {
                round,
                combo,
            }))
        });
        *slot = Some(record(&self.dispatcher, done));
    }

    fn cancel_recording(&self) {
        drop(lock(&self.recording).take());
    }

    fn open_folder(&self, path: &Path) {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let code = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                w!("open"),
                wide.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        } as isize;
        // ShellExecuteW 回傳值大於 32 才是成功
        if code <= 32 {
            log(format!(
                "[ui] open log folder failed: path={} error={} (code={code})",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
    }

    fn has_cache(&self) -> bool {
        self.cache.is_some()
    }

    fn clear_cache(&self) -> Option<usize> {
        self.cache.as_ref().map_or(Some(0), |cache| cache.clear())
    }

    fn pick_glossary_file(&self, round: u64) {
        let ui = self.ui.clone();
        // 系統選檔對話框會卡住呼叫的執行緒，不能在 UI 執行緒上跑
        std::thread::spawn(move || {
            let path = json_dialog().pick_file();
            ui.post(UiEvent::Settings(SettingsEvent::GlossaryFilePicked {
                round,
                path,
            }));
        });
    }

    fn pick_glossary_save_path(&self, round: u64, file_name: String) {
        let ui = self.ui.clone();
        std::thread::spawn(move || {
            let path = json_dialog().set_file_name(file_name).save_file();
            ui.post(UiEvent::Settings(SettingsEvent::GlossarySavePathPicked {
                round,
                path,
            }));
        });
    }

    fn local_snapshot(&self) -> crate::local::Snapshot {
        crate::local::get()
            .map(|hub| hub.snapshot())
            .unwrap_or_default()
    }

    fn local_command(&self, cmd: crate::local::Command) {
        match crate::local::get() {
            Some(hub) => hub.command(cmd),
            None => log(format!(
                "[settings] local hub missing, command dropped: {cmd:?}"
            )),
        }
    }

    fn scan_running_accounts(&self) {
        self.post_blocking("running account scan", running::running_accounts, |names| {
            SettingsEvent::RunningAccounts { names }
        });
    }

    fn detect_installs(&self) {
        self.post_blocking("install detection", install::detect_installs, |installs| {
            SettingsEvent::InstallsDetected { installs }
        });
    }

    fn pick_game_folder(&self, round: u64) {
        let ui = self.ui.clone();
        std::thread::spawn(move || {
            let path = rfd::FileDialog::new().pick_folder();
            ui.post(UiEvent::Settings(SettingsEvent::GameFolderPicked {
                round,
                path,
            }));
        });
    }

    fn verify_account(
        &self,
        round: u64,
        name: String,
        password: Zeroizing<String>,
        confirmed: bool,
    ) {
        self.post_later(
            async move {
                let running = if confirmed {
                    false
                } else {
                    match tokio::task::spawn_blocking(running::running_accounts).await {
                        Ok(names) => is_running(&names, &name),
                        Err(e) => {
                            log(format!("[settings] running account scan failed: {e}"));
                            true
                        }
                    }
                };
                let result = if running {
                    log("[settings] account verification blocked: account is running");
                    Err(VerifyError::Running)
                } else {
                    let machine = login::machine_id();
                    login::verify_account(&name, &password, &machine)
                        .await
                        .map_err(VerifyError::Login)
                };
                let outcome = outcome_label(&result);
                log(format!(
                    "[settings] account verification finished: result={outcome}"
                ));
                SettingsEvent::AccountVerified { round, result }
            },
            move |message| SettingsEvent::AccountVerified {
                round,
                result: Err(VerifyError::Login(LoginError::Protocol(message))),
            },
        );
    }
}

fn json_dialog() -> rfd::FileDialog {
    rfd::FileDialog::new().add_filter("JSON", &["json"])
}

static NEXT_ROUND: AtomicU64 = AtomicU64::new(1);

/// 一個按鈕觸發的背景工作的輪次：結果回來時比對編號，過期或作廢的結果丟掉。
///
/// 編號全域遞增，不同元件的結果就算走同一種事件也不會撞號。
#[derive(Debug)]
pub struct Round {
    /// log 用的工作名稱。
    label: &'static str,
    current: Option<u64>,
    invalidated: bool,
}

impl Round {
    /// `label` 是 log 用的工作名稱（如 `"test connection"`）。
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
            current: None,
            invalidated: false,
        }
    }

    /// 開始新的一輪（舊的一輪就此過期），回傳本輪編號。
    pub fn start(&mut self) -> u64 {
        let round = NEXT_ROUND.fetch_add(1, Ordering::Relaxed);
        self.current = Some(round);
        self.invalidated = false;
        round
    }

    /// 作廢還沒回來的結果（等待期間表單被改過）；按鈕仍忙到結果回來為止。
    pub fn invalidate(&mut self) {
        self.invalidated = self.current.is_some();
    }

    /// 放棄本輪：立刻解除忙碌，之後回來的結果一律丟掉（給不會再有結果的工作，如取消錄熱鍵）。
    pub fn cancel(&mut self) {
        self.current = None;
        self.invalidated = false;
    }

    /// 結果回來：只有本輪且沒被作廢才回 `true`；本輪的結果一律解除忙碌。
    pub fn finish(&mut self, round: u64) -> bool {
        let current = self.current == Some(round);
        if current {
            self.current = None;
        }
        if !current || self.invalidated {
            log(format!(
                "[ui] {} result discarded: state changed meanwhile",
                self.label
            ));
            return false;
        }
        true
    }

    /// 本輪還在等結果。
    pub fn busy(&self) -> bool {
        self.current.is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::input::dispatcher::Dispatcher;

    #[test]
    fn running_check_ignores_ascii_case() {
        let names = vec!["Alice".to_string()];
        assert!(is_running(&names, "alice"));
        assert!(!is_running(&names, "alicia"));
    }

    #[test]
    fn outcome_labels_carry_no_payload() {
        assert_eq!(outcome_label(&Ok(AccountKind::Steam)), "Steam");
        assert_eq!(outcome_label(&Err(VerifyError::Running)), "Running");
        let rejected = Err(VerifyError::Login(LoginError::Rejected {
            raw: "secret".into(),
        }));
        assert_eq!(outcome_label(&rejected), "Rejected");
        assert!(!outcome_label(&rejected).contains("secret"));
    }

    #[test]
    fn a_panicking_task_still_delivers_its_failure_event() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (poster, inbox) = UiPoster::for_test();
        let dispatcher = Arc::new(Mutex::new(Dispatcher::new()));
        let env = RealEnv::new(rt.handle().clone(), poster, dispatcher, None);
        let mut event = None;
        let logged = crate::logs::capture(|| {
            env.post_later(async { panic!("boom") }, |message| {
                SettingsEvent::UpdateChecked {
                    round: 3,
                    result: Err(message),
                }
            });
            event = inbox.recv_timeout(Duration::from_secs(30)).ok();
        });
        assert!(logged.contains("[settings] background task panicked: boom"));
        assert_eq!(
            event,
            Some(UiEvent::Settings(SettingsEvent::UpdateChecked {
                round: 3,
                result: Err("boom".into()),
            }))
        );
    }
}
