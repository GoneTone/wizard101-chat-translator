# 帳號平台自動判斷 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 帳號對話框拿掉平台選項，存檔前登入驗證一次決定平台；帳號或密碼錯誤顯示易懂訊息；舊帳號啟動遇到平台不符時自動更正成 Steam。

**Architecture:** 登入模組把伺服器拒絕原因分類成平台不符／帳號密碼錯誤／其他，並提供只用官網方式登入一次的 `verify_account`。設定介面透過 `SettingsEnv` 在背景驗證、結果以 `SettingsEvent::AccountVerified` 回到對話框。啟動流程遇到官網帳號平台不符時回報 `Failure::KindCorrected`，`app_main` 寫回設定檔，各個持有帳號清單的介面在收到這個狀態時各自更正。

**Tech Stack:** Rust、egui／eframe、egui_kittest、tokio。

**Spec:** `docs/superpowers/specs/2026-11-29-account-platform-detect-design.md`

## Global Constraints

- 密碼、ck2、Steam 票據不可出現在 log、錯誤訊息或明文檔案；明文密碼用 `Zeroizing<String>` 傳遞。
- 伺服器原因比對：去掉頭尾空白後整句相等。平台不符是 `AccountClientMismatch`，帳號密碼錯誤是 `WebAuthBase::ProcessRequest: result is FAIL`。
- 新字串補齊 `src/i18n/locales/{zh-TW,en-US,zh-CN}.json`；中文用全形標點，句尾標點三種語言一致；測試一律經 key 取字。
- log 訊息用英文、沿用 `[login]`／`[launch]`／`[settings]` 前綴，只記帳號 id、不記帳號名稱。
- 註解預設一行、只寫 WHY；公開項目一行 `///`。
- 整合測試放 `tests/it/`。
- 每次 commit 前：`cargo fmt --check`、`cargo clippy -j 4 --all-targets -- -D warnings`、`cargo test -j 4 -- --test-threads=4` 全過。
- commit message 英文 conventional commits，結尾 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`。不要 push。

## Review Focus

1. 驗證還沒回來時取消、關閉或改了欄位：晚到的結果要丟掉，不能存出帳號（Task 5 測試）。
2. 帳號名稱頭尾有空白：驗證用去掉空白後的名稱，跟存下來的一致（Task 5 測試）。
3. 執行中名單的大小寫與存的帳號名不同：仍要視為執行中、先確認（Task 4 測試）。
4. 平台更正時設定視窗沒開：設定檔照樣寫回，下次開啟顯示 Steam（Task 2 測試）。
5. 平台更正後啟動視窗與設定頁的「已更正」訊息不能因為帳號內容變了就被清掉（Task 3 測試）。

---

### Task 1: 登入回應分類與驗證函式

**Files:**
- Modify: `src/launcher/login.rs`
- Modify: `src/ui/settings/launch_window.rs`（`failure_text`）
- Modify: `src/i18n/locales/{zh-TW,en-US,zh-CN}.json`
- Create: `tests/it/login_platform_probe.rs`；Modify: `tests/it/main.rs`

**Interfaces:**
- Produces:
  - `LoginError::PlatformMismatch`、`LoginError::WrongCredentials`（新變體，`Rejected { raw }` 留給其他原因）。
  - `pub const PLATFORM_MISMATCH: &str = "AccountClientMismatch";`、`pub const WRONG_CREDENTIALS: &str = "WebAuthBase::ProcessRequest: result is FAIL";`（`login.rs`）。
  - `pub fn kind_from_sign_in(result: Result<LoginOutcome, LoginError>) -> Result<AccountKind, LoginError>`：`Ok` → `Official`、`Err(PlatformMismatch)` → `Steam`、其餘原樣回傳錯誤。
  - `pub async fn verify_account(account: &str, password: &str, machine: &str) -> Result<AccountKind, LoginError>`：`sign_in(.., None)` 後交給 `kind_from_sign_in`；成功時的 ck2 直接丟掉。
  - `pub fn login_error_text(e: &LoginError) -> String`（`launch_window.rs`）：`Connect`／`Protocol` 沿用 `launch.failed_connect`／`launch.failed_protocol`；`WrongCredentials` → `launch.wrong_credentials`；`PlatformMismatch` → `PLATFORM_MISMATCH` 原文；`Rejected { raw }` → `raw`。`failure_text` 的 `Failure::Login(e)` 改成呼叫它。
  - i18n `launch.wrong_credentials`：zh-TW「帳號或密碼錯誤。」、en-US「Incorrect account name or password.」、zh-CN「账号或密码错误。」

- [ ] **Step 1: 寫失敗的測試**（`login.rs` 的 `mod tests`；改寫既有的 `auth_response_surfaces_server_reason`）

```rust
#[test]
fn auth_response_classifies_known_reasons() {
    let reject = |reason| parse_auth_response(&response_body(0x0d, 0, b"", reason), &OFFER).and_then(Result::err);
    assert_eq!(reject("AccountClientMismatch"), Some(LoginError::PlatformMismatch));
    assert_eq!(reject(" WebAuthBase::ProcessRequest: result is FAIL "), Some(LoginError::WrongCredentials));
    assert_eq!(reject("Something AccountClientMismatch"), Some(LoginError::Rejected { raw: "Something AccountClientMismatch".into() }));
    assert_eq!(reject(""), Some(LoginError::Rejected { raw: "0xd".into() }));
}

#[test]
fn sign_in_result_decides_the_account_kind() {
    let ok = Ok(LoginOutcome { user_id: "1".into(), ck2: "x".into() });
    assert_eq!(kind_from_sign_in(ok), Ok(AccountKind::Official));
    assert_eq!(kind_from_sign_in(Err(LoginError::PlatformMismatch)), Ok(AccountKind::Steam));
    assert_eq!(kind_from_sign_in(Err(LoginError::WrongCredentials)), Err(LoginError::WrongCredentials));
    let connect = LoginError::Connect("timed out".into());
    assert_eq!(kind_from_sign_in(Err(connect.clone())), Err(connect));
}
```

`launch_window.rs` 加測試：`login_error_text(&LoginError::WrongCredentials) == t("launch.wrong_credentials", &[])`、`login_error_text(&LoginError::Rejected { raw: "Banned".into() }) == "Banned"`、`login_error_text(&LoginError::PlatformMismatch) == "AccountClientMismatch"`。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib launcher::login -- --test-threads=4`
Expected: 編譯失敗（變體與函式不存在）。

- [ ] **Step 3: 實作上面 Interfaces 列的項目與三份語系字串**

分類放在 `parse_auth_response` 取得 `reason` 之後；現有的 `[login] server rejected sign-in` log 照舊記原文。

- [ ] **Step 4: 加預設不跑的實測** `tests/it/login_platform_probe.rs`（在 `tests/it/main.rs` 登記）

`#[ignore = "signs in to the official login server with a real account; run only with the user's consent"]`。從環境變數 `W101_CONFIG` 指的設定檔取第一個 `AccountKind::Steam` 帳號，解密密碼，`verify_account(&name, &password, &machine_id())` 應回 `Ok(AccountKind::Steam)`；再用錯誤密碼應回 `Err(LoginError::WrongCredentials)`。只 `println!` 結果，不印帳號名稱與密碼。

- [ ] **Step 5: 跑測試確認通過**

Run: `cargo test -j 4 --lib launcher::login -- --test-threads=4` 與 `cargo test -j 4 --lib ui::settings::launch_window -- --test-threads=4`
Expected: PASS。

- [ ] **Step 6: 全套檢查後 commit**

```bash
git commit -m "feat(login): classify platform mismatch and wrong credentials"
```

---

### Task 2: 啟動時更正官網帳號的平台並寫回設定

**Files:**
- Modify: `src/launcher/orchestrate.rs`（`Failure`、`attempt`、tests 的 `Fake`）
- Modify: `src/launcher/accounts.rs`（`correct_kind`）
- Modify: `src/app_main.rs`（`launch`、`status_sink`）
- Modify: `src/ui/settings/launch_window.rs`（`failure_text`）
- Modify: 三份語系檔

**Interfaces:**
- Consumes: `LoginError::PlatformMismatch`（Task 1）。
- Produces:
  - `Failure::KindCorrected(AccountKind)`：帶更正後的平台（目前只會是 `Steam`）。
  - `pub fn correct_kind(cfg: &mut Config, id: &str, kind: AccountKind) -> bool`（`accounts.rs`）：找到該 id 且平台不同才改、回 `true`。
  - `status_sink(ui: UiPoster, in_flight: Arc<Mutex<HashSet<String>>>, settings: Arc<RwLock<Config>>, path: PathBuf) -> StatusSink`：收到 `Failed(KindCorrected(kind))` 時先以 `edit_then_save(&settings, "accounts", |cfg| { correct_kind(cfg, id, kind); }, |cfg| save_config(&path, cfg))` 存檔並 `report_save`，再照舊送 `UiEvent::LaunchStatus`。
  - i18n `launch.kind_corrected`：zh-TW「已更正帳號類型，請再啟動一次。」、en-US「Account type corrected. Please launch again.」、zh-CN「已更正账号类型，请再启动一次。」；`failure_text` 的 `KindCorrected(_)` 用它。

- [ ] **Step 1: 寫失敗的測試**

`orchestrate.rs` tests（把 `Fake.reject` 改成帶 `LoginError`，例如 `reject: Option<(&'static str, LoginError)>`，既有用法改成 `LoginError::Rejected { raw }`）：

```rust
#[tokio::test]
async fn official_account_with_a_platform_mismatch_is_corrected_to_steam() {
    // Fake 對帳號 "a" 回 LoginError::PlatformMismatch
    // 斷言 launch_accounts 的結果是 ("a", LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam)))，且沒有 spawn
}

#[tokio::test]
async fn steam_account_with_a_platform_mismatch_is_not_corrected() {
    // 帳號 "s"（Steam）回 PlatformMismatch
    // 斷言結果是 Failed(Failure::Login(LoginError::PlatformMismatch))
}
```

`accounts.rs` tests：

```rust
#[test]
fn correct_kind_changes_only_that_account() {
    // cfg 存 a(Official)、b(Official)
    assert!(correct_kind(&mut cfg, "a", AccountKind::Steam));
    assert_eq!(stored(&cfg)[0].kind, AccountKind::Steam);
    assert_eq!(stored(&cfg)[1].kind, AccountKind::Official);
    assert!(!correct_kind(&mut cfg, "a", AccountKind::Steam));
    assert!(!correct_kind(&mut cfg, "missing", AccountKind::Steam));
}
```

`app_main.rs` tests：既有的 `an_account_is_freed_as_soon_as_it_has_a_result` 改用新簽名；新增：

```rust
#[test]
fn a_kind_correction_is_saved_before_the_status_is_posted() {
    // tempdir 裡的 config 路徑；settings 存 a(Official)
    // sink("a", &LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam)))
    // 斷言 stored(&read(&settings))[0].kind == Steam、load_config(path) 裡也是 Steam
    // 斷言 posted == [UiEvent::ConfigSaved, UiEvent::LaunchStatus { id: "a", status: Failed(KindCorrected(Steam)) }]
}
```

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib launcher:: app_main -- --test-threads=4`
Expected: 編譯失敗（`KindCorrected`、`correct_kind` 不存在）。

- [ ] **Step 3: 實作**

`attempt` 的 `sign_in` 錯誤對應：`account.kind == Official` 且錯誤是 `PlatformMismatch` → `Failure::KindCorrected(AccountKind::Steam)`，並 log `[launch] account {id}: platform mismatch, kind corrected to Steam`；其餘照舊 `Failure::Login`。`launch` 改收 `&Arc<RwLock<Config>>` 與 `&Path`，把兩者交給 `status_sink`。

- [ ] **Step 4: 跑測試確認通過**

Run: 同 Step 2。Expected: PASS。

- [ ] **Step 5: 全套檢查後 commit**

```bash
git commit -m "feat(launch): correct an official account's platform on a mismatch"
```

---

### Task 3: 介面同步平台更正

**Files:**
- Modify: `src/ui/settings/launch_list.rs`（`set_status`）
- Modify: `src/ui/settings/accounts_pane.rs`（`apply` 的 `LaunchStatus`）
- Modify: `src/ui/settings/window/mod.rs`（`apply` 的 `LaunchStatus`）
- Test: `src/ui/settings/launch_list.rs` tests、`tests/it/accounts_settings.rs`

**Interfaces:**
- Consumes: `Failure::KindCorrected`（Task 2）、`accounts::correct_kind`（Task 2）。
- Produces: 收到 `LaunchStatus::Failed(Failure::KindCorrected(kind))` 時：
  - `LaunchList::set_status`：把該帳號的 `kind` 改成 `kind` 再記狀態。
  - `AccountsPane::apply`：草稿帳號的 `kind` 一起改。
  - `SettingsWindow::apply`：再對 `self.saved` 呼叫 `accounts::correct_kind`，不算未存的變更。

- [ ] **Step 1: 寫失敗的測試**

`launch_list.rs`：

```rust
#[test]
fn kind_correction_updates_the_account_and_keeps_its_message() {
    let mut state = LaunchList::new(three(), &[]); // three() 的 "a" 是 Official
    let corrected = LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam));
    state.set_status("a", corrected.clone());
    assert_eq!(state.accounts()[0].kind, AccountKind::Steam);
    // 設定存檔後 App 會 reload：用更正後的清單 set_accounts，訊息仍在
    let reloaded = state.accounts().to_vec();
    state.set_accounts(reloaded, &[]);
    assert_eq!(state.status("a"), Some(&corrected));
}
```

`tests/it/accounts_settings.rs`：

```rust
#[test]
fn kind_correction_updates_the_badge_without_unsaved_changes() {
    let mut h = open(&two_accounts(), FakeEnv::default());
    launch_status(&mut h, "a", LaunchStatus::Failed(Failure::KindCorrected(AccountKind::Steam)));
    assert!(has_label(&h, &card_label("alice", &[tr("accounts.kind_steam")])));
    assert!(has_label(&h, &tr("launch.kind_corrected")));
    assert!(!h.state().win.has_unsaved());
    assert_eq!(stored(&saved_cfg(&mut h))[0].kind, AccountKind::Steam);
}
```

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib ui::settings::launch_list -- --test-threads=4` 與 `cargo test -j 4 --test it accounts_settings -- --test-threads=4`
Expected: FAIL（平台沒變）。

- [ ] **Step 3: 實作 Interfaces 列的三處**

- [ ] **Step 4: 跑測試確認通過**（同 Step 2）

- [ ] **Step 5: 全套檢查後 commit**

```bash
git commit -m "feat(ui): follow a corrected account platform in both windows"
```

---

### Task 4: 設定介面的背景驗證工作

**Files:**
- Modify: `src/ui/settings/env.rs`
- Modify: `src/ui/settings/window/mod.rs`、`src/ui/settings/wizard/mod.rs`（事件分派）
- Modify: `tests/common/settings_env.rs`、`tests/it/ui_probe.rs`（`NoopEnv`）、`tests/settings_host.rs`（`SharedEnv`）

**Interfaces:**
- Consumes: `login::verify_account`、`login::machine_id`（Task 1）。
- Produces:
  - `SettingsEnv::verify_account(&self, round: u64, name: String, password: Zeroizing<String>, confirmed: bool)`：背景執行；`confirmed == false` 時先重新掃描執行中帳號（`spawn_blocking(running::running_accounts)`），名稱在裡面就回 `Err(VerifyError::Running)` 不登入；否則 `verify_account(&name, &password, &machine_id())`。完成後投遞 `AccountVerified`；panic 時投遞 `Err(VerifyError::Login(LoginError::Protocol(message)))`。
  - `pub enum VerifyError { Running, Login(LoginError) }`（`env.rs`，`Debug, Clone, PartialEq`）。
  - `SettingsEvent::AccountVerified { round: u64, result: Result<AccountKind, VerifyError> }`。
  - `pub fn is_running(names: &[String], name: &str) -> bool`（`env.rs`，不分 ASCII 大小寫）。
  - `FakeEnv.verifications: RefCell<Vec<(u64, String, String, bool)>>`（round、名稱、密碼、confirmed），測試用它取 round 送回結果。
  - `SettingsWindow::apply` 把 `AccountVerified` 交給 `accounts.apply`；精靈忽略它。
  - log：`[settings] account verification blocked: account is running`、`[settings] account verification finished: result=…`（只記 `Official`／`Steam`／錯誤種類，不記名稱與密碼）。

- [ ] **Step 1: 寫失敗的測試**（`env.rs` tests）

```rust
#[test]
fn running_check_ignores_ascii_case() {
    let names = vec!["Alice".to_string()];
    assert!(is_running(&names, "alice"));
    assert!(!is_running(&names, "alicia"));
}
```

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib ui::settings::env -- --test-threads=4`
Expected: 編譯失敗。

- [ ] **Step 3: 實作 Interfaces 列的項目，並更新三個假 env**

- [ ] **Step 4: 跑測試確認通過**（同 Step 2，另跑 `cargo test -j 4 --test it --no-run` 與 `cargo test -j 4 --test settings_host --no-run` 確認假 env 編得過）

- [ ] **Step 5: 全套檢查後 commit**

```bash
git commit -m "feat(settings): verify an account in the background"
```

---

### Task 5: 帳號對話框改成存檔前驗證

**Files:**
- Modify: `src/ui/settings/account_dialog.rs`
- Modify: `src/ui/settings/accounts_pane.rs`
- Modify: 三份語系檔
- Test: `tests/it/accounts_settings.rs`

**Interfaces:**
- Consumes: `SettingsEnv::verify_account`、`SettingsEvent::AccountVerified`、`VerifyError`（Task 4）；`login_error_text`（Task 1）；`dialog::confirm`；`decrypt_password`／`encrypt_password`。
- Produces:
  - `AccountDialog::show(&mut self, ui: &Ui, accounts: &[Account], env: &dyn SettingsEnv, launching: bool) -> Choice<Account>`；`launching` 是這個帳號（原本的 id）正在啟動中。
  - `AccountDialog::verified(&mut self, round: u64, result: &Result<AccountKind, VerifyError>)`；`AccountsPane::apply` 收到 `AccountVerified` 時轉給開著的對話框。
  - 對話框流程（狀態用 `Round`，`label = "account verification"`）：
    1. 按儲存且欄位檢查通過：編輯時名稱（去掉頭尾空白後）與密碼都沒改 → 直接 `Done(original)`，不驗證。
    2. 要用的密碼：有輸入就用輸入的；否則 `decrypt_password(original.password_dpapi)`，失敗 → 顯示 `accounts.password_unreadable`，不送出。
    3. `launching` 為真 → 先顯示確認；否則 `env.verify_account(round, name, password, false)`。
    4. 結果 `Ok(kind)` → 帳號的 `kind = kind`、密碼有輸入就加密存入 → `Done`。`Err(Running)` → 顯示確認。`Err(Login(e))` → 對話框內顯示 `login_error_text(&e)`（紅字），不關窗。
    5. 確認選繼續 → `env.verify_account(round, name, password, true)`；選取消 → 回到對話框，不存。
    6. 驗證中：欄位與儲存停用、顯示 `accounts.verifying`；取消或關閉時 `Round::cancel`，晚到的結果被 `finish` 丟掉。
  - 拿掉類型列；說明改成一段 `accounts.hint_verify`（放在帳號名稱欄上方或下方，由實作決定）。
  - log：`[settings] verifying account {id} (new={is_new})`、確認的選擇 `[settings] running account verification confirmed|cancelled: {id}`。
  - i18n 新增：
    - `accounts.hint_verify`：zh-TW「輸入遊戲帳號名稱與密碼。儲存時會登入驗證一次，並自動判斷是官網還是 Steam 帳號。」、en-US「Enter the game account name and password. Saving signs in once to verify them and detects whether it is an official or Steam account.」、zh-CN「输入游戏账号名称与密码。保存时会登录验证一次，并自动判断是官网还是 Steam 账号。」
    - `accounts.verifying`：「驗證中…」／「Verifying…」／「验证中…」
    - `accounts.confirm_verify_running`（參數 `{name}`）：「「{name}」正在遊戲中。儲存前會登入驗證一次，遊戲中的這個帳號可能會斷線。要繼續嗎？」／「"{name}" is in the game. Saving signs in once to verify it, which may disconnect that game session. Continue?」／「“{name}”正在游戏中。保存前会登录验证一次，游戏中的这个账号可能会断线。要继续吗？」
    - `button.continue`：「繼續」／「Continue」／「继续」
    - `accounts.password_unreadable`：「讀不到原本存的密碼，請重新輸入密碼。」／「The saved password can't be read. Please enter the password again.」／「读不到原本保存的密码，请重新输入密码。」
  - i18n 刪除：`accounts.field_kind`、`accounts.hint_official`、`accounts.hint_steam`。

- [ ] **Step 1: 寫失敗的測試**（`tests/it/accounts_settings.rs`；需要可解密密碼的測試用 `encrypt_password` 建帳號）

```rust
#[test]
fn saving_a_new_account_verifies_then_commits_the_detected_kind() {
    // 新增、名稱 "  carol "、密碼 "s3cret"、按儲存
    // env.verifications 一筆：("carol", "s3cret", confirmed=false)；commits 為空；顯示 accounts.verifying；儲存停用
    // 送回 AccountVerified { round, result: Ok(AccountKind::Steam) }
    // commits 一筆，carol.kind == Steam，密碼解得回 "s3cret"
}

#[test]
fn wrong_credentials_stay_in_the_dialog() {
    // 送回 Err(VerifyError::Login(LoginError::WrongCredentials))
    // 對話框仍開著、顯示 tr("launch.wrong_credentials")（theme::ERROR）、commits 為空、儲存可再按
}

#[test]
fn a_running_account_asks_before_verifying() {
    // 送回 Err(VerifyError::Running) → 出現 accounts.confirm_verify_running
    // 按 button.continue → verifications 第二筆 confirmed=true；按取消的版本則沒有第二筆、對話框仍開著
}

#[test]
fn a_launching_account_asks_first_without_a_background_check() {
    // launch_status(&mut h, "a", LaunchStatus::LoggingIn) 後編輯 a 改名稱並儲存
    // 直接出現確認、verifications 為空；按繼續後才有一筆 confirmed=true
}

#[test]
fn editing_the_name_verifies_with_the_saved_password() {
    // a 的 password_dpapi = encrypt_password("old")；只改名稱為 "alice2"
    // verifications 一筆 ("alice2", "old", false)
}

#[test]
fn an_unreadable_saved_password_asks_for_a_new_one() {
    // a 的 password_dpapi = "00"；只改名稱 → 顯示 accounts.password_unreadable，verifications 為空
}

#[test]
fn saving_without_changes_closes_without_verifying() {
    // 編輯 a 直接按儲存 → 對話框關閉、verifications 為空
}

#[test]
fn a_late_result_after_cancel_is_discarded() {
    // 按儲存後按取消，再送回 Ok(Official) → commits 為空
}
```

改寫既有測試：`saving_a_new_account_commits_it_with_an_encrypted_password`（不再點類型；改走驗證流程）、`editing_without_a_password_keeps_the_old_one`（用可解密的密碼並送回驗證結果）。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --test it accounts_settings -- --test-threads=4`
Expected: FAIL（存檔沒有送出驗證）。

- [ ] **Step 3: 實作 Interfaces 列的流程、介面與語系變更**

- [ ] **Step 4: 跑測試確認通過**（同 Step 2；另跑 `cargo test -j 4 --test it no_hardcoded_ui_text -- --test-threads=4`）

- [ ] **Step 5: 全套檢查後 commit**

```bash
git commit -m "feat(settings): verify accounts on save and detect their platform"
```

---

### Task 6: 文件

**Files:**
- Modify: `README.md`、`README_ZH-TW.md`、`README_ZH-CN.md`（多帳號一鍵登入段落）

- [ ] **Step 1: 更新三份 README**

- 新增帳號只要帳號與密碼；儲存時會登入驗證一次並自動判斷官網或 Steam 帳號；帳號或密碼錯誤、連不上時不能存。
- 正在遊戲中的帳號，儲存前會先詢問，因為驗證可能讓它斷線。
- 「伺服器拒絕登入時顯示原文」改成：帳號或密碼錯誤顯示易懂的訊息，其他原因顯示伺服器原文。
- 不寫設定鍵名、介面上的按鈕文字與快捷鍵。

- [ ] **Step 2: 全套檢查後 commit**

```bash
git commit -m "docs: describe account verification and platform detection"
```
