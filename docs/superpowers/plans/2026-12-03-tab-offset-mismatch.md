# 分頁偏移改版偵測 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 目前分頁偏移改從 AddLine 機器碼推導，分頁按鈕文字偏移對不上時跟掛入失敗一樣回報版本不相容。

**Architecture:** `add_line::locate` 在定位 AddLine 後多讀函式本體，解出唯一的 `cmp r32,[r64+disp32]` 位移放進 `AddLineSite`；reader 把它存在連線狀態裡傳給 `chat_tabs` 的讀取函式。`read_tabs` 重新找按鈕時做健全檢查，不合格就拆掉 hook、記住這個 PID，之後 `read_new` 對同一程序直接回 `GameNotRunning::VersionMismatch`。

**Tech Stack:** Rust、`FakeMemory` 測試替身、cargo。

**Spec:** `docs/superpowers/specs/2026-12-03-tab-offset-mismatch-design.md`

## Global Constraints

- log 一律英文、前綴 `[reader]`，經 `log(...)`（`src/logs/mod.rs`），不可 `println!`／`eprintln!`；不合格的 log 與回報訊息要含 `does not fit this game build`。
- 註解與 docstring 用中文全形標點，實作註解預設一行、只寫 WHY；模組／公開項目有 `///` 一行摘要。
- 整合測試寫在 `tests/it/` 既有模組，不在 `tests/` 另開檔。
- cargo 一律 `-j 4`，測試加 `-- --test-threads=4`；完整 `cargo test` 每個 task 結束時只跑一次。
- commit message 英文 conventional commits，結尾 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`；commit 前 `cargo fmt --check`、`cargo clippy -j 4 --all-targets -- -D warnings`、`cargo test -j 4 -- --test-threads=4` 全過。
- 1.620 實值：AddLine 內 `44 3B BF A8 07 00 00`（`cmp r15d,[rdi+0x7A8]`）位於函式開頭 `+0x5B0`，函式本體到第一組 `CC CC` 約 `0xDDA` bytes；`LABEL_OFFSET = 0x2E8`。

## Review Focus

1. 載入畫面、角色選擇畫面找不到聊天框時，不得回報不相容（Task 3 `missing_chatbox_is_not_a_tab_mismatch`）。
2. 隱藏分頁（文字為空字串或 `<string;...>`）的按鈕標頭合法，不得誤報（Task 3 `hidden_tab_buttons_pass_the_label_check`、Task 3 單元測試）。
3. 判定不相容後，同一程序不得每輪重新寫入 hook 再拆掉（Task 3 `tab_mismatch_is_not_rehooked_on_the_same_process`）。
4. `cmp` 用 SIB 定址（ModRM 低 3 位元為 `100`）時 disp32 不在固定位置，不得誤取（Task 1 `cur_tab_offset_skips_sib_operands`）。
5. AddLine 內出現兩條候選 `cmp` 時要報不相容，不可任取一條（Task 1 `cur_tab_offset_rejects_zero_or_many`）。

---

### Task 1: 從 AddLine 推導目前分頁偏移

**Files:**
- Modify: `src/reader/hook/add_line.rs`（`AddLineSite`、`locate`、新常數與函式、單元測試）
- Modify: `tests/common/fake_game.rs`（`ADDLINE_NEW_BUILD` 補 `cmp`、`place_addline` 區段加大、新常數 `CUR_TAB`）
- Modify: `tests/golden/hook_stubs.json`（三筆 `addline_hex` 結尾補 `443bbfa8070000`）

**Interfaces:**
- Produces: `pub const BODY_READ: usize = 0x1000;`
- Produces: `pub fn decode_cur_tab_offset(body: &[u8]) -> Result<u64, String>`
- Produces: `AddLineSite` 新欄位 `pub cur_tab_offset: u64`
- Produces（測試）：`tests/common/fake_game.rs` 的 `pub const CUR_TAB: u64 = 0x7A8;`

- [ ] **Step 1: 寫失敗的單元測試**（`add_line.rs` 的 `mod tests`）

```rust
/// 1.620 的函式本體樣本：開頭、填充、cmp、jne、結尾填充。
fn body_with(cmps: &[&str]) -> Vec<u8> {
    let mut body = unhex(V1_620_BUILD);
    for cmp in cmps {
        body.extend([0x90; 16]);
        body.extend(unhex(cmp));
        body.extend([0x75, 0x31]);
    }
    body.extend([0xCC, 0xCC]);
    body.extend(unhex("443bbf10080000")); // 填充之後的不算
    body
}

#[test]
fn cur_tab_offset_comes_from_the_only_cmp() {
    assert_eq!(decode_cur_tab_offset(&body_with(&["443bbfa8070000"])), Ok(0x7A8));
}

#[test]
fn cur_tab_offset_rejects_zero_or_many() {
    assert!(decode_cur_tab_offset(&body_with(&[])).is_err());
    assert!(decode_cur_tab_offset(&body_with(&["443bbfa8070000", "3b81b0070000"])).is_err());
}

#[test]
fn cur_tab_offset_skips_sib_operands() {
    // cmp eax,[rsp+0x7A0] 帶 SIB，不是候選
    assert_eq!(
        decode_cur_tab_offset(&body_with(&["3b8424a0070000", "443bbfa8070000"])),
        Ok(0x7A8)
    );
}
```

另把 `locate_returns_lea_address_and_pushes` 補一行 `assert_eq!(site.cur_tab_offset, 0x7A8);`，並讓它與 `locate_rejects_unaligned_match` 用的位元組含 `cmp`（`memory_with` 的區段大小改為 `BODY_READ`，位元組改放 `body_with(&["443bbfa8070000"])`）。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --lib reader::hook::add_line -- --test-threads=4`
Expected: 編譯失敗，`decode_cur_tab_offset`／`cur_tab_offset` 不存在。

- [ ] **Step 3: 實作**

- `decode_cur_tab_offset`：截到第一組 `CC CC`（沒有就用整段），找所有 `[\x40-\x4F]?\x3B[\x80-\xBF]` 起頭、後接 4 bytes disp32 的位置，略過 ModRM 低 3 位元為 `100`（SIB）者；恰好一處回其 disp32（`u32` 轉 `u64`），否則回帶命中數與各命中位移的錯誤字串。用 `pattern::compile` 或逐 byte 掃描皆可。
- `locate`：`decode_prologue` 之後讀 `mem.read(addr, BODY_READ)?`，失敗訊息 `AddLine at {addr:#x}: {why}` 包成 `HookError::Mismatch`；填 `cur_tab_offset`。
- `fake_game.rs`：`ADDLINE_NEW_BUILD` 結尾加 `"443bbfa8070000"`；`place_addline` 的區段大小改 `0x1000`（`place` 會補 `CC`）；加 `CUR_TAB`。
- `hook_stubs.json`：三筆 `addline_hex` 結尾補 `443bbfa8070000`；`output` 不變（stub 與跳轉不含此值）。

- [ ] **Step 4: 跑測試確認通過**

Run: `cargo test -j 4 --lib reader::hook::add_line -- --test-threads=4` 與 `cargo test -j 4 --test it hooks_golden -- --test-threads=4`
Expected: 全過。

- [ ] **Step 5: 檢查並 commit**

```bash
git add src/reader/hook/add_line.rs tests/common/fake_game.rs tests/golden/hook_stubs.json
git commit -m "feat(reader): derive the current chat tab offset from AddLine"
```

---

### Task 2: 分頁讀取改用推導出的偏移

**Files:**
- Modify: `src/reader/chat_tabs.rs`（移除 `CUR_TAB_OFFSET`、兩個讀取函式加參數）
- Modify: `src/reader/mem_reader.rs`（`Attached` 存偏移、傳入讀取函式、`hook sites located` log）
- Modify: `src/reader/ui_tree.rs`（測試呼叫點）
- Modify: `tests/it/mem_reader.rs`、`tests/it/reader_golden.rs`（`CUR_TAB_OFFSET` → `fake_game::CUR_TAB` 或字面值 `0x7A8`）

**Interfaces:**
- Consumes: `AddLineSite::cur_tab_offset`（Task 1）
- Produces: `pub fn read_current_tab(mem: &dyn ProcessMemory, chatbox: u64, cur_tab_offset: u64) -> Option<i32>`
- Produces: `pub fn read_tab_state(mem: &dyn ProcessMemory, chatbox: u64, cur_tab_offset: u64, buttons: &[(i32, Window)]) -> Result<TabState, TabError>`
- Produces: `Attached` 新欄位 `cur_tab: u64`（`connect` 建立時為 0，`attach` 在 `add_line::locate` 之後設定）

- [ ] **Step 1: 改測試呼叫點**：`reader_golden.rs` 與 `ui_tree.rs` 的呼叫補上偏移參數 `0x7A8`；`mem_reader.rs` 改用 `CUR_TAB`。`hook sites located` 的 log 斷言（若有）改成含 `cur_tab=0x7a8`。

- [ ] **Step 2: 跑測試確認失敗**

Run: `cargo test -j 4 --test it reader_golden -- --test-threads=4`
Expected: 編譯失敗（參數數量不符）。

- [ ] **Step 3: 實作**：照 Interfaces 改簽名；`mem_reader.rs` 的 `read_tabs`／`current_tab` 傳 `self.conn().cur_tab`；`attach` 的 log 在 `lea_disp={lea_disp}` 後加 `, cur_tab={:#x}`。

- [ ] **Step 4: 跑測試確認通過**

Run: `cargo test -j 4 --test it mem_reader reader_golden -- --test-threads=4` 與 `cargo test -j 4 --lib reader -- --test-threads=4`
Expected: 全過。

- [ ] **Step 5: 檢查並 commit**

```bash
git add src/reader tests/it
git commit -m "refactor(reader): read the current tab at the offset found in AddLine"
```

---

### Task 3: 分頁按鈕對不上時回報版本不相容

**Files:**
- Modify: `src/reader/chat_tabs.rs`（標頭檢查函式與單元測試）
- Modify: `src/reader/mem_reader.rs`（`read_tabs` 檢查、記住不相容 PID、`connect` 擋同一程序）
- Modify: `tests/it/mem_reader.rs`（新測試；沒有按鈕的既有測試補按鈕）

**Interfaces:**
- Consumes: `LABEL_OFFSET`、`TAB_BUTTONS`、`SSO_CAPACITY`、`MAX_LABEL_CHARS`（`chat_tabs.rs` 既有）
- Produces: `pub fn label_header_mismatch(mem: &dyn ProcessMemory, buttons: &[(i32, Window)]) -> Result<Option<String>, MemError>` —— 回第一顆標頭不合法的說明（按鈕名稱、`+0x2e8`、size、capacity），全部合法回 `None`。
- Produces: `WizChatReader` 新欄位 `tab_mismatch: Option<(u32, String)>`（PID, 說明）

合法判準（spec 定案）：`SSO_CAPACITY - 1 <= capacity <= MAX_LABEL_CHARS` 且 `size <= capacity`；size 0 也合法。

- [ ] **Step 1: 寫失敗的單元測試**（`chat_tabs.rs`，沿用 `put_label`）

```rust
#[test]
fn label_headers_accept_empty_inline_and_heap_strings() {
    // 空字串、SSO、heap 都合法；容量 < 7、size > capacity、容量過大都不合法
}
```

斷言：在 `0x1000`、`0x2000`、`0x3000` 放 `("", 7)`、`("主要的", 7)`、`("<string;GUI2_00000365>", 23)` 三顆按鈕（`Window { addr: at - LABEL_OFFSET }`），回 `Ok(None)`；再分別放 capacity 3、`size=9 capacity=7`、capacity `MAX_LABEL_CHARS + 1` 的標頭，回 `Ok(Some(msg))` 且 `msg` 含按鈕名稱與 `size=`、`capacity=`。

- [ ] **Step 2: 寫失敗的整合測試**（`tests/it/mem_reader.rs` 分頁段）

- `bad_tab_label_header_is_a_version_mismatch`：`tab_game(&[("MainFilterButton", "主要的")], 0)`，把 `BUTTONS + LABEL_OFFSET + 0x18` 的 capacity 改成 `3`；`connected` 後 `tab_state()` 為 `None`、`anchored()` 為 false；`read_new()` 回 `Err(GameNotRunning::VersionMismatch(msg))`，`msg` 含 `does not fit this game build` 與 `MainFilterButton`；hook 已還原（沿用既有測試檢查跳轉點位元組回到 `root_bytes`／`addline_bytes` 的寫法）；log 有一行含 `[reader] chat tab buttons do not fit this game build`。
- `chatbox_without_tab_buttons_is_a_version_mismatch`：`Game::new()`（有聊天框、沒按鈕），結果同上，`msg` 含 `no chat tab buttons`。
- `tab_mismatch_is_not_rehooked_on_the_same_process`：觸發上一個情境後記下 `g.mem.ops().len()`，再呼叫 `read_new()` 兩次，都回 `VersionMismatch` 且 ops 數不變。
- `missing_chatbox_is_not_a_tab_mismatch`：root 底下不放聊天框（沿用 `tab_state_is_none_without_a_chatbox` 的設定），`tab_state()` 為 `None` 且 `anchored()` 仍為 true。
- `hidden_tab_buttons_pass_the_label_check`：改寫 `no_visible_tab_buttons_are_not_rescanned_every_poll`，用 `put_buttons(&g, &[], &all_hidden)` 放九顆空文字的隱藏按鈕，原斷言不變並補 `anchored()` 為 true。

其他「有聊天框、呼叫 `tab_state()`、卻沒放按鈕」的既有測試，補 `put_buttons(&g, &[("MainFilterButton", "主要的")], &[])`（或 `put_buttons_under`），讓它們測的行為不受新規則影響。

- [ ] **Step 3: 跑測試確認失敗**

Run: `cargo test -j 4 --test it mem_reader -- --test-threads=4`
Expected: 新測試失敗（`tab_state` 仍回 `Some`、`read_new` 仍成功）。

- [ ] **Step 4: 實作**

- `chat_tabs.rs`：`label_header_mismatch`，按鈕名稱由 `TAB_BUTTONS` 依編號查。
- `mem_reader.rs` 的 `read_tabs`：只在重新找按鈕的那一刻檢查 —— 找到 0 顆回說明 `no chat tab buttons under chat box {chatbox:#x}`；`label_header_mismatch` 回 `Some` 用其說明。不合格時呼叫新方法 `reject_tab_layout(detail)`：寫 log `[reader] chat tab buttons do not fit this game build (slot=, pid=): {detail}`、`teardown()`、`tab_mismatch = Some((pid, detail))`，`read_tabs` 回 `Ok(None)`。
- `connect`：取得 `pid` 後、`attach` 前，若 `tab_mismatch` 的 PID 相同就 `teardown()` 並回 `GameNotRunning::VersionMismatch(format!("chat tab buttons do not fit this game build: {detail} (pid={pid})"))`；PID 不同就清掉 `tab_mismatch`。

- [ ] **Step 5: 跑測試確認通過**

Run: `cargo test -j 4 --test it mem_reader -- --test-threads=4` 與 `cargo test -j 4 --lib reader::chat_tabs -- --test-threads=4`
Expected: 全過。

- [ ] **Step 6: 檢查並 commit**

```bash
git add src/reader tests/it
git commit -m "feat(reader): report a version mismatch when chat tab buttons do not fit"
```

---

### Task 4: 實機驗證

需遊戲已登入進世界內；開程式前先問使用者。

- [ ] **Step 1:** `cargo run -j 4`，stderr 導到 scratchpad 檔案。確認 log 有 `hook sites located ... cur_tab=0x7a8`、`chat tabs current=0, visible=[...]`，請使用者切分頁確認翻譯視窗跟著切。
- [ ] **Step 2:** 暫把 `LABEL_OFFSET` 改成 `0x2E0` 重跑：確認 log 有 `chat tab buttons do not fit this game build`、翻譯視窗顯示版本不相容（請使用者看畫面），且 log 沒有反覆 `AddLine hook installed`。改回 `0x2E8`（`git diff` 確認無殘留）。
- [ ] **Step 3:** 結束程式（WM_CLOSE），回報結果。
