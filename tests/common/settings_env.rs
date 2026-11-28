//! 設定介面測試用的假 `SettingsEnv`：記下每一種發起的工作，譯文快取的有無與筆數、選檔結果的路徑可設定。
//!
//! 給了 `dispatcher` 時，錄熱鍵改掛真的錄製器，錄到的結果收進 `recorded`。
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio_util::sync::{CancellationToken, DropGuard};
use wizard101_chat_translator::config::services::ServiceSpec;
use wizard101_chat_translator::input::dispatcher::SharedDispatcher;
use wizard101_chat_translator::input::recorder::{Recording, record};
use wizard101_chat_translator::launcher::install::Install;
use wizard101_chat_translator::local::store::{Installed, Manifest};
use wizard101_chat_translator::local::{Command, Snapshot};
use wizard101_chat_translator::ui::settings::env::SettingsEnv;
use zeroize::Zeroizing;

#[derive(Default)]
pub struct FakeEnv {
    pub tests: RefCell<Vec<(u64, ServiceSpec, String)>>,
    /// 每次測試交出去的 guard 對應的權杖；被取消表示表單中斷了那次測試。
    pub test_tokens: RefCell<Vec<CancellationToken>>,
    pub lists: RefCell<Vec<(u64, ServiceSpec)>>,
    pub checks: RefCell<Vec<u64>>,
    pub recordings: RefCell<Vec<u64>>,
    pub cancels: Cell<usize>,
    pub opened: RefCell<Vec<PathBuf>>,
    /// `None` 是沒有譯文快取；否則是清除時回報的筆數。
    pub cache: Option<usize>,
    pub cleared: Cell<usize>,
    /// 清除時刪檔失敗。
    pub clear_fails: bool,
    pub dispatcher: Option<SharedDispatcher>,
    pub recorded: Arc<Mutex<Vec<String>>>,
    pub recording: RefCell<Option<Recording>>,
    pub file_picks: RefCell<Vec<u64>>,
    pub save_picks: RefCell<Vec<(u64, String)>>,
    /// 選檔與存檔對話框「選到」的路徑；測試自己帶著它把結果送回介面。
    pub picked_path: Option<PathBuf>,
    /// `local_snapshot` 回傳的內容；測試自己改。
    pub snapshot: RefCell<Snapshot>,
    /// 收到的本地模型指令。
    pub commands: RefCell<Vec<Command>>,
    /// 測試要送回的執行中帳號名（`RunningAccounts`）。
    pub running: Vec<String>,
    /// 測試要送回的安裝位置（`InstallsDetected`）。
    pub installs: Vec<Install>,
    /// 要求掃描執行中帳號的次數。
    pub running_scans: Cell<usize>,
    /// 要求偵測安裝的次數。
    pub install_detections: Cell<usize>,
    pub folder_picks: RefCell<Vec<u64>>,
    /// 收到的帳號驗證要求：round、名稱、密碼、confirmed。
    pub verifications: RefCell<Vec<(u64, String, String, bool)>>,
    /// 每次驗證要求帶的帳號 id。
    pub verified_ids: RefCell<Vec<String>>,
}

impl SettingsEnv for FakeEnv {
    fn test_connection(&self, round: u64, spec: ServiceSpec, target: String) -> DropGuard {
        self.tests.borrow_mut().push((round, spec, target));
        let token = CancellationToken::new();
        self.test_tokens.borrow_mut().push(token.clone());
        token.drop_guard()
    }
    fn list_models(&self, round: u64, spec: ServiceSpec) {
        self.lists.borrow_mut().push((round, spec));
    }
    fn check_update(&self, round: u64) {
        self.checks.borrow_mut().push(round);
    }
    fn record_hotkey(&self, round: u64) {
        self.recordings.borrow_mut().push(round);
        if let Some(d) = &self.dispatcher {
            drop(self.recording.take());
            let sink = self.recorded.clone();
            let done = Box::new(move |combo| sink.lock().unwrap().push(combo));
            *self.recording.borrow_mut() = Some(record(d, done));
        }
    }
    fn cancel_recording(&self) {
        self.cancels.set(self.cancels.get() + 1);
        drop(self.recording.take());
    }
    fn open_folder(&self, path: &Path) {
        self.opened.borrow_mut().push(path.to_path_buf());
    }
    fn has_cache(&self) -> bool {
        self.cache.is_some()
    }
    fn clear_cache(&self) -> Option<usize> {
        self.cleared.set(self.cleared.get() + 1);
        (!self.clear_fails).then(|| self.cache.unwrap_or(0))
    }
    fn pick_glossary_file(&self, round: u64) {
        self.file_picks.borrow_mut().push(round);
    }
    fn pick_glossary_save_path(&self, round: u64, file_name: String) {
        self.save_picks.borrow_mut().push((round, file_name));
    }
    fn local_snapshot(&self) -> Snapshot {
        self.snapshot.borrow().clone()
    }
    fn local_command(&self, cmd: Command) {
        self.commands.borrow_mut().push(cmd);
    }
    fn scan_running_accounts(&self) {
        self.running_scans.set(self.running_scans.get() + 1);
    }
    fn detect_installs(&self) {
        self.install_detections
            .set(self.install_detections.get() + 1);
    }
    fn pick_game_folder(&self, round: u64) {
        self.folder_picks.borrow_mut().push(round);
    }
    fn verify_account(
        &self,
        round: u64,
        id: String,
        name: String,
        password: Zeroizing<String>,
        confirmed: bool,
    ) {
        self.verified_ids.borrow_mut().push(id);
        self.verifications
            .borrow_mut()
            .push((round, name, password.to_string(), confirmed));
    }
}

/// 一個已下載（`complete`）或下載中的模型；repo 為 `org/<id>`，量化 Q4_K_M，所需 `required` 位元組。
pub fn installed(id: &str, complete: bool, required: u64) -> Installed {
    Installed {
        id: id.into(),
        manifest: Manifest {
            repo: format!("org/{id}"),
            quant: "Q4_K_M".into(),
            files: vec![],
            mtp: None,
            moe: false,
            has_builtin_mtp: false,
            required,
            measured: None,
            layers: 0,
        },
        complete,
    }
}
