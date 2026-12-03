# 啟動前先確認登入伺服器 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 每批啟動先探測登入伺服器，全部位址拒絕連線就在約 3 秒內整批停下，並在啟動視窗用一張卡片顯示原因。

**Architecture:** 新模組 `launcher::connect` 提供「同時連所有位址」的 `connect_any`，登入（含新增／編輯帳號的驗證）與啟動前的探測 `login::login_refused` 都用它。`orchestrate::launch_accounts` 把 `prepare` 拆成「本機判定」與「排進更新檢查」兩段，中間經 `LauncherDeps` 探測並回報。介面經 `UiEvent::LoginRefused` 把結果送到 `LaunchHost`，再由新的 `server_card` 畫在安裝狀態卡之前。

**Tech Stack:** Rust、tokio（`net::lookup_host`、`TcpStream`、`time::timeout`）、egui／egui_kittest。

**Spec:** `docs/superpowers/specs/2026-12-03-maintenance-detect-design.md`

## Global Constraints

- 主機名稱沿用 `login.rs` 的 `LOGIN_ADDR`（`"login.us.wizard101.com:12000"`），不另寫一份；不寫死 IP。
- 所有位址**同時**連；探測整體逾時 5 秒；`sign_in` 不加每個位址的逾時，維持整體 30 秒。
- 只有「至少一個位址，且全部都是 `ErrorKind::ConnectionRefused`」才算被拒絕；其他情況（沒有位址、DNS 失敗、逾時、有一個連上、其他錯誤）都算正常、不擋。
- 錯誤文字只用系統錯誤原文（第一個位址的 `io::Error` 的 `to_string()`），不加推測。
- log 一律 `log(...)`、前綴 `[launch]`、英文。
- 新字串只有 `launch.server_title`：en-US `"Game server"`、zh-CN `"游戏服务器"`、zh-TW `"遊戲伺服器"`；卡片內文沿用 `launch.failed_connect`。測試一律經 key 取字。
- 不改更新下載的重試規則。
- 檢查指令（記憶：限制並行數）：`cargo fmt --check`、`cargo clippy -j 4 --all-targets -- -D warnings`、`cargo test -j 4 -- --test-threads=4`；全套測試每個 task 只在 commit 前跑一次。
- 註解與 docstring 用繁體中文全形標點、預設一行；commit message 英文 conventional commits，結尾加 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`。

## Review Focus

1. 只有部分位址拒絕、其他連得上 → 正常啟動，且用連上的那台登入（Task 1 `one_open_address_is_enough`）。
2. 解析不到任何位址（DNS 失敗或空清單）→ 不擋（Task 1 `no_addresses_is_not_refused`、`an_unresolvable_host_is_not_refused`）。
3. 整批都是已在執行或密碼解不開的帳號 → 完全不探測、不碰網路（Task 2 `no_probe_when_nothing_needs_the_server`）。
4. 官網與 Steam 帳號混在同一批 → 只探測一次，兩種帳號都被擋（Task 2 `refused_login_blocks_every_account_before_the_check`）。
5. 系統錯誤原文很長、視窗縮到最小 → 卡片內換行，帳號列照常可捲動、按鈕可再試（Task 3 `a_long_refusal_wraps_inside_the_server_card`）。

---

### Task 1: 同時連線的共用函式、登入改用它、登入埠探測

**Files:**
- Create: `src/launcher/connect.rs`
- Modify: `src/launcher/mod.rs`（加 `pub mod connect;`）
- Modify: `src/launcher/login.rs`（`sign_in` 改用 `connect_any`；新增 `login_refused`）

**Interfaces:**
- Produces:
  - `connect.rs`：
    - `pub struct ConnectError { pub error: std::io::Error, pub all_refused: bool }`（`Debug`）：全部失敗時第一個位址（依解析順序）的錯誤；`all_refused` 只有「至少一個位址且全部都是 `ErrorKind::ConnectionRefused`」時為 `true`。
    - `pub async fn connect_first(addrs: &[SocketAddr]) -> Result<TcpStream, ConnectError>`：同時連每個位址，回最先連上的（其餘取消）；空清單回 `all_refused: false` 的錯誤。
    - `pub async fn connect_any(addr: &str) -> Result<TcpStream, ConnectError>`：`tokio::net::lookup_host` 後呼叫 `connect_first`；DNS 失敗回 `all_refused: false`。
  - `login.rs`：`pub async fn login_refused() -> Option<String>`：`tokio::time::timeout(PROBE_TIMEOUT, connect_any(LOGIN_ADDR))`，`PROBE_TIMEOUT = 5 秒`；全部被拒絕回 `Some(error.to_string())`，連上（立刻 drop）、逾時、其他錯誤都回 `None`。

- [ ] **Step 1: 寫失敗的測試**（`connect.rs` 的 `#[cfg(test)] mod tests`）

```rust
/// 綁定後立刻放掉的本機埠：連過去會被拒絕。
fn closed_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

#[tokio::test]
async fn every_address_refused_is_all_refused() {
    let err = connect_first(&[closed_addr(), closed_addr()]).await.unwrap_err();
    assert!(err.all_refused);
    assert_eq!(err.error.kind(), std::io::ErrorKind::ConnectionRefused);
}

#[tokio::test]
async fn one_open_address_is_enough() {
    let open = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addrs = [closed_addr(), open.local_addr().unwrap()];
    let stream = connect_first(&addrs).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), addrs[1]);
}

#[tokio::test]
async fn no_addresses_is_not_refused() {
    assert!(!connect_first(&[]).await.unwrap_err().all_refused);
}

#[tokio::test]
async fn an_unreachable_address_is_not_refused() {
    // 不可路由的位址：逾時或其他錯誤都不能算拒絕
    let addrs = ["10.255.255.1:12000".parse().unwrap()];
    let result = tokio::time::timeout(Duration::from_millis(200), connect_first(&addrs)).await;
    assert!(!matches!(result, Ok(Err(e)) if e.all_refused));
}

#[tokio::test]
async fn an_unresolvable_host_is_not_refused() {
    assert!(!connect_any("host.invalid:12000").await.unwrap_err().all_refused);
}
```

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib launcher::connect -- --test-threads=4`
Expected: 編譯失敗（`connect_first` 未定義）

- [ ] **Step 3: 實作 `connect.rs`，並讓 `login.rs` 使用它**

- `connect_first`：`futures_util::stream::FuturesUnordered` 裝帶索引的 `TcpStream::connect`，第一個 `Ok` 就回傳；全部失敗時取索引最小的錯誤。
- `sign_in`：`TcpStream::connect(LOGIN_ADDR)` 換成 `connect_any(LOGIN_ADDR)`，`LoginError::Connect(e.error.to_string())`，既有的 log 與整體 30 秒逾時不變。
- `login_refused`：記一行 log，例如 `[launch] login server probe: refused=true elapsed=3012ms error=...`；逾時記 `timed_out=true`。
- 模組頂端 `//!` 一行說明，公開項目寫 `///`。

- [ ] **Step 4: 跑測試確認通過**

Run: `cargo test -j 4 --lib launcher:: -- --test-threads=4`
Expected: `connect` 5 passed，`login` 的既有測試照常通過

- [ ] **Step 5: 品質檢查並 commit**

先跑 Global Constraints 的三項檢查，全部通過後：
```bash
git add src/launcher/connect.rs src/launcher/mod.rs src/launcher/login.rs docs/superpowers/specs/2026-12-03-maintenance-detect-design.md docs/superpowers/plans/2026-12-03-maintenance-detect.md
git commit -m "feat(launcher): connect to every login address at once and probe it before launching"
```

---

### Task 2: 啟動流程先探測、被拒絕就整批停下

**Files:**
- Modify: `src/launcher/orchestrate.rs`（`Failure`、`LauncherDeps`、`SystemDeps`、`prepare`、`launch_accounts`、測試的 `Fake`）
- Modify: `src/ui/settings/launch_window.rs:56-95`（`failure_text`、`status_color` 加新變體）
- Modify: `src/ui/events.rs`（`UiEvent::LoginRefused`）
- Modify: `src/ui/app.rs:669` 附近（轉給 `LaunchHost`）
- Modify: `src/ui/launch_host.rs`（狀態欄位與 setter）
- Modify: `src/app_main.rs:638`、`:731` 附近（`SystemDeps` 新欄位與 sink）

**Interfaces:**
- Consumes: `login::login_refused() -> Option<String>`（Task 1）
- Produces:
  - `Failure::LoginRefused`（不帶資料）；`failure_text` → `t("launch.not_started")`，`status_color` → `theme::TEXT_SECONDARY`（同 `Failure::Patch`）。
  - `LauncherDeps::login_refused(&self) -> impl Future<Output = Option<String>> + Send`
  - `LauncherDeps::report_login(&self, refused: Option<&str>)`：`None` 表示正常（收起卡片）。
  - `pub type LoginSink = Box<dyn Fn(Option<&str>) + Send + Sync>;`，`SystemDeps` 加 `pub on_login: LoginSink`。
  - `UiEvent::LoginRefused(Option<String>)`
  - `LaunchHost::set_login_refused(&mut self, refused: Option<String>)`、`LaunchHost::login_refused(&self) -> Option<&str>`；欄位關窗也保留。

- [ ] **Step 1: 寫失敗的測試**（`orchestrate.rs` 測試模組）

`Fake` 加欄位 `refused: Option<String>`（預設 `None`）、`probes: AtomicUsize`、`login_reports: Mutex<Vec<Option<String>>>`；`login_refused` 遞增 `probes` 並在 `events` 推 `"probe"`，回 `self.refused.clone()`；`report_login` 記進 `login_reports`。

```rust
#[tokio::test]
async fn refused_login_blocks_every_account_before_the_check() {
    let fake = Fake { refused: Some("refused".into()), ..Fake::default() };
    let selected = [account("o", AccountKind::Official), account("s", AccountKind::Steam)];
    let results = launch_accounts(&selected, &fake).await;
    for id in ["o", "s"] {
        assert_eq!(*status_of(&results, id), LaunchStatus::Failed(Failure::LoginRefused));
    }
    assert_eq!(fake.probes.load(Ordering::SeqCst), 1);
    assert_eq!(fake.checks.load(Ordering::SeqCst), 0);
    assert!(fake.spawned.lock().unwrap().is_empty());
    assert_eq!(*fake.login_reports.lock().unwrap(), [Some("refused".to_string())]);
}

#[tokio::test]
async fn the_probe_runs_after_waiting_and_before_the_install_check() {
    let fake = Fake::default();
    launch_accounts(&[account("o", AccountKind::Official)], &fake).await;
    let events = fake.events.lock().unwrap();
    let at = |e: &str| events.iter().position(|x| x.starts_with(e)).unwrap();
    assert!(at("o Waiting") < at("probe"));
    assert!(at("probe") < at("check "));
    assert_eq!(*fake.login_reports.lock().unwrap(), [None]);
}

#[tokio::test]
async fn no_probe_when_nothing_needs_the_server() {
    let fake = Fake { running: Mutex::new(vec!["a-name".into()]), ..Fake::default() };
    launch_accounts(&[account("a", AccountKind::Official)], &fake).await;
    assert_eq!(fake.probes.load(Ordering::SeqCst), 0);
    assert!(fake.login_reports.lock().unwrap().is_empty());
}
```

再加一個本機失敗維持原結果的測試 `local_failures_keep_their_own_result_when_refused`：`Fake` 加 `no_password: Option<&'static str>`，讓該帳號的 `password` 回 `None`。在 `refused` 為 `Some` 時，該帳號是 `Failed(Failure::Password)`，另一個帳號是 `Failed(Failure::LoginRefused)`。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib launcher::orchestrate -- --test-threads=4`
Expected: 編譯失敗（`Failure::LoginRefused`、`login_refused` 未定義）

- [ ] **Step 3: 實作**

- `prepare` 拆成兩個函式：`judge`（現在的本機判定＋回報 `Waiting`，回 `Result<(&Install, Zeroizing<String>), LaunchStatus>`），以及排進檢查（呼叫 `PatchWait::enter(deps, install, true)`，得到現在的 `Prepared`）。
- `launch_accounts`：所有帳號先 `judge`。有任何 `Ok` 才 `deps.login_refused().await`，並 `deps.report_login(refused.as_deref())`。被拒絕時，每個 `Ok` 都換成 `Err(LaunchStatus::Failed(Failure::LoginRefused))`，記 `[launch] login server refused; blocking N account(s)`。否則照舊排進檢查，後面的官網／Steam 分流不變。
- `SystemDeps`：`login_refused` 呼叫 `login::login_refused()`，`report_login` 呼叫 `on_login`。
- `app_main.rs`：比照 `patch_sink` 寫 `login_sink(ui)`，post `UiEvent::LoginRefused(refused.map(str::to_owned))`。
- `app.rs`：`UiEvent::LoginRefused(r) => self.launch.set_login_refused(r)`。
- `launch_window.rs`：`failure_text`、`status_color` 加 `Failure::LoginRefused`。

- [ ] **Step 4: 跑測試確認通過**

Run: `cargo test -j 4 --lib launcher::orchestrate -- --test-threads=4`
Expected: 全部通過（含既有測試）

- [ ] **Step 5: 品質檢查並 commit**

```bash
git add src/launcher/orchestrate.rs src/ui/settings/launch_window.rs src/ui/events.rs src/ui/app.rs src/ui/launch_host.rs src/app_main.rs
git commit -m "feat(launch): stop the batch when the login server refuses connections"
```

---

### Task 3: 啟動視窗的「遊戲伺服器」卡片

**Files:**
- Create: `src/ui/settings/server_card.rs`
- Modify: `src/ui/settings/mod.rs`（`mod server_card;`）
- Modify: `src/ui/settings/launch_window.rs`（`show` 多一個參數，在 `board_card` 前畫卡片）
- Modify: `src/ui/launch_host.rs`（把狀態傳給 `show`）
- Modify: `src/i18n/locales/en-US.json`、`zh-CN.json`、`zh-TW.json`（`launch.server_title`，放在 `launch.not_started` 附近）
- Modify: `tests/it/launch_window.rs`、`tests/layout_audit.rs`（呼叫端加參數、新測試、新場景）

**Interfaces:**
- Consumes: `LaunchHost::login_refused()`（Task 2）
- Produces:
  - `pub(super) fn server_card(ui: &mut Ui, error: &str)`：用 `widgets::card`，內距、粗體標題的樣式同 `patch_card::board_card`；標題 `t("launch.server_title")`，內文 `t("launch.failed_connect", &[("error", error)])`，錯誤色、自動換行。
  - `launch_window::show(ui, list, patch, login_refused: Option<&str>, auto_close) -> Vec<LaunchAction>`；`Some` 時在 `board_card` 前呼叫 `server_card`。

- [ ] **Step 1: 寫失敗的測試**（`tests/it/launch_window.rs`）

`Window` 加 `login_refused: Option<String>`（預設 `None`），`show` 呼叫傳 `w.login_refused.as_deref()`。

```rust
#[test]
fn a_refused_login_shows_the_server_card_once_and_rows_not_started() {
    let mut h = window(three(), &["a", "b"], &[]);
    h.state_mut().login_refused = Some("os error 10061".into());
    for id in ["a", "b"] {
        h.state_mut().list.set_status(id, LaunchStatus::Failed(Failure::LoginRefused));
    }
    run(&mut h);
    let text = t("launch.failed_connect", &[("error", "os error 10061")]);
    assert_eq!(h.query_all_by_label(&text).count(), 1);
    h.get_by_label(&tr("launch.server_title"));
    assert_eq!(h.query_all_by_label(&tr("launch.not_started")).count(), 2);
    assert!(!launch_disabled(&h, 0), "a blocked row can be retried");
}

#[test]
fn the_server_card_hides_when_the_login_server_answers() {
    let mut h = window(three(), &[], &[]);
    h.state_mut().login_refused = Some("x".into());
    run(&mut h);
    h.get_by_label(&tr("launch.server_title"));
    h.state_mut().login_refused = None;
    run(&mut h);
    assert!(!has_label(&h, &tr("launch.server_title")));
}

#[test]
fn a_long_refusal_wraps_inside_the_server_card() {
    let mut h = window_sized(theme::LAUNCH_MIN_SIZE, three(), &[], &[]);
    h.state_mut().login_refused = Some("由於目標電腦拒絕連線，無法連線。 (os error 10061) ".repeat(4));
    run(&mut h);
    let card = h.get_by_label(&tr("launch.server_title")).rect();
    let width = theme::LAUNCH_MIN_SIZE.x;
    assert!(card.right() <= width, "the card stays inside the window");
    // 列表照常可捲到最後一個帳號
    // （沿用 the_patch_card_scrolls_with_the_list_at_min_size 的捲動與斷言方式）
}
```

`a_long_refusal_wraps_inside_the_server_card` 的捲動斷言，照同檔 `the_patch_card_scrolls_with_the_list_at_min_size` 的寫法補完：捲到底後最後一個帳號的〔啟動〕可見。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --test it launch_window -- --test-threads=4`
Expected: 編譯失敗（`show` 參數數量不符）

- [ ] **Step 3: 實作 `server_card`、改 `show` 與 `LaunchHost::show`，加三個語系的 `launch.server_title`**

- [ ] **Step 4: 跑測試確認通過**

Run: `cargo test -j 4 --test it launch_window -- --test-threads=4`
Expected: 全部通過

- [ ] **Step 5: layout audit 加場景**

`tests/layout_audit.rs` 的 `launch_states`：狀態 tuple 加 `Option<String>`；場景清單加 `"login_refused"`，其中 `b`～`e` 都設 `Failed(Failure::LoginRefused)`，`login_refused` 設 `Some("由於目標電腦拒絕連線，無法連線。 (os error 10061)".into())`。

Run: `cargo test -j 4 --test layout_audit -- --test-threads=4`
Expected: 通過。產出 `launch_*_login_refused` 截圖，打開確認卡片在 Steam 提示下方、帳號列上方，文字沒有超出卡片。

- [ ] **Step 6: 品質檢查並 commit**

```bash
git add src/ui/settings/server_card.rs src/ui/settings/mod.rs src/ui/settings/launch_window.rs src/ui/launch_host.rs src/i18n/locales/en-US.json src/i18n/locales/zh-CN.json src/i18n/locales/zh-TW.json tests/it/launch_window.rs tests/layout_audit.rs
git commit -m "feat(ui): show a game server card when the login server refuses"
```

---

### Task 4: 實機驗證

- [ ] **Step 1: 建置發行版並複製到 `_exe_test`**

Run: `cargo build -j 4 --release`，再把 exe 複製到 `_exe_test/`。

- [ ] **Step 2: 維護結束後，請使用者用 `_exe_test` 的 exe 按〔啟動〕**

開視窗、送輸入前要先問過使用者。確認：
- 照常開遊戲，啟動時間沒有明顯變長。
- 設定頁新增或編輯一個帳號，驗證照常成功。
- `app.log` 有 `[launch] login server probe: ... refused=false`。

- [ ] **Step 3: 下次維護時**（合併前做不到的話，記在 PR 描述的待驗證項目）

確認約 3 秒內出現卡片、帳號列顯示「未啟動」，`app.log` 有 `refused=true` 與擋下的帳號數；新增帳號約 3 秒顯示「無法連線到登入伺服器」。
