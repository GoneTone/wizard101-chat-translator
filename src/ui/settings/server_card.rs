//! 啟動視窗的「遊戲伺服器」卡片：登入伺服器拒絕連線時顯示一次原因。

use eframe::egui::{Frame, Label, Margin, RichText, Ui};

use super::theme;
use super::widgets::{card, hint};
use crate::i18n::t;

/// 粗體標題＋錯誤色的系統錯誤原文（自動換行），樣式同安裝狀態卡。
pub(super) fn server_card(ui: &mut Ui, error: &str) {
    card(ui, |ui| {
        Frame::new()
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let title = RichText::new(t("launch.server_title", &[]))
                    .font(theme::bold(theme::TEXT_SIZE));
                ui.add(Label::new(title));
                hint(
                    ui,
                    &t("launch.failed_connect", &[("error", error)]),
                    theme::ERROR,
                );
            });
    });
}
