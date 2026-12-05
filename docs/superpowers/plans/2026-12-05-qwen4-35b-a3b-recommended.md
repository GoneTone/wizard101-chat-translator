# 推薦模型新增 Qwen4-35B-A3B Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 推薦清單加上 `unsloth/Qwen4-35B-A3B-GGUF`，精靈不自動挑。

**Architecture:** 只在 `src/local/catalog.rs` 的 `RECOMMENDED` 常數最後加一筆；下載、分檔、相容判斷都沿用既有流程。另補一個測試，鎖住「只有內顯、大 RAM 時精靈不會因 MoE 的 `Offload` 挑到高階模型」。

**Tech Stack:** Rust、cargo。

**Spec:** `docs/superpowers/specs/2026-12-05-qwen4-35b-a3b-recommended-design.md`

## Global Constraints

- cargo 一律限制並行：`-j 4`、測試加 `-- --test-threads=4`。
- 測試的文件註解一行、中文全形標點；不寫實作層 `//` 註解。
- commit message 用英文 conventional commits，結尾附 `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`。
- commit 前跑 `cargo fmt --check`、`cargo clippy --all-targets -j 4 -- -D warnings`、`cargo test -j 4 -- --test-threads=4`，全過才 commit；不 push。
- 在原目錄開分支 `feat/qwen4-35b-recommended`，不建 worktree。

## Review Focus

- 只有內顯（VRAM 為 0）、系統記憶體很大：所有非 MoE 是 `Slow`、MoE 是 `Offload`，精靈仍要挑 Gemma 4 12B QAT，不可挑 26B／35B —— Task 1 的新測試鎖住。
- 所有推薦都 `Smooth`：精靈仍挑 Gemma 4 12B QAT —— 既有測試 `wizard_skips_high_end_models` 已涵蓋。

---

### Task 1: 加入推薦項目並更新 spec

**Files:**
- Modify: `src/local/catalog.rs:13-38`（`RECOMMENDED`）、`src/local/catalog.rs:52`（測試文件註解）、同檔 `mod tests` 新增測試
- Modify: `docs/superpowers/specs/2026-10-25-local-model-design.md:151,164,166,190`
- 一併 commit：`docs/superpowers/specs/2026-12-05-qwen4-35b-a3b-recommended-design.md`、本計畫檔

**Interfaces:**
- Consumes: `Recommended { repo, wizard }`、`wizard_pick`、`Fit`（皆既有）
- Produces: 無

- [ ] **Step 1: 開分支**

Run: `git switch -c feat/qwen4-35b-recommended`

- [ ] **Step 2: 寫失敗的測試**

在 `catalog.rs` 的 `mod tests` 加：

```rust
/// 內顯大 RAM 時 MoE 是 Offload，精靈仍不挑高階模型。
#[test]
fn wizard_skips_high_end_moe_offload() {
    assert!(RECOMMENDED
        .iter()
        .any(|r| r.repo == "unsloth/Qwen4-35B-A3B-GGUF" && !r.wizard));
    let fits: Vec<_> = RECOMMENDED
        .iter()
        .map(|r| {
            let moe = r.repo.contains("-A4B-") || r.repo.contains("-A3B-");
            (r, if moe { Fit::Offload } else { Fit::Slow })
        })
        .collect();
    assert_eq!(
        wizard_pick(&fits).unwrap().repo,
        "unsloth/gemma-4-12B-it-qat-GGUF"
    );
}
```

- [ ] **Step 3: 確認它失敗**

Run: `cargo test -j 4 --lib local::catalog -- --test-threads=4`
Expected: `wizard_skips_high_end_moe_offload` FAIL（第一個 `assert!` 不成立）。

- [ ] **Step 4: 實作**

- `RECOMMENDED` 最後加 `Recommended { repo: "unsloth/Qwen4-35B-A3B-GGUF", wizard: false }`。
- `wizard_skips_high_end_models` 的文件註解「六個推薦」改成「七個推薦」。

- [ ] **Step 5: 確認通過**

Run: `cargo test -j 4 --lib local::catalog -- --test-threads=4`
Expected: catalog 的四個測試全 PASS。

- [ ] **Step 6: 更新舊 spec**

`2026-10-25-local-model-design.md`：
- 第 151 行「下表高階兩項為否」→「下表高階三項為否」。
- 推薦表第 164 行後加一列：`| 高階（大 RAM，MoE） | Qwen4-35B-A3B（MoE） | \`unsloth/Qwen4-35B-A3B-GGUF\` | 35.18 GB（UD-Q4_K_M） |`
- 第 166 行後補一句：「Qwen4-35B-A3B 於 2026-12-05 查證：Apache-2.0、非 gated；每個量化版本都分成兩個檔案。」
- 第 190 行「高階的 26B／27B 不自動挑」→「高階的 26B／27B／35B 不自動挑」。

- [ ] **Step 7: 全套檢查**

Run: `cargo fmt --check`、`cargo clippy --all-targets -j 4 -- -D warnings`、`cargo test -j 4 -- --test-threads=4`
Expected: 零警告、全部通過（patch fetch 測試偶發失敗時先單獨重跑再判斷）。

- [ ] **Step 8: Commit**

```bash
git add src/local/catalog.rs docs/superpowers/specs/2026-10-25-local-model-design.md docs/superpowers/specs/2026-12-05-qwen4-35b-a3b-recommended-design.md docs/superpowers/plans/2026-12-05-qwen4-35b-a3b-recommended.md
git commit -m "feat(local): recommend unsloth/Qwen4-35B-A3B-GGUF" -m "Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```
