//! 設定視窗與首次設定精靈共用的元件：卡片、設定列、開關、按鈕、收合區塊、按鍵帽、提示與結果；輸入欄位在 `fields`。
//!
//! 用到 `fonts_egui` 的粗體與圖示字族，畫之前要先 `fonts_egui::install`。

use std::sync::Arc;

use eframe::egui::style::{ScrollStyle, StyleModifier, WidgetVisuals};
use eframe::egui::{
    Align, Align2, AsIdSalt, Color32, ComboBox, CornerRadius, FontId, FontSelection, Frame, Galley,
    Id, Label, Layout, Margin, Pos2, Rangef, Rect, Response, RichText, Role, ScrollArea, Sense,
    Shape, Stroke, StrokeKind, Style, TextStyle, TextWrapMode, Tooltip, Ui, UiBuilder, UiKind,
    UiStackInfo, Vec2, WidgetInfo, WidgetText, lerp, pos2, text::LayoutJob, vec2,
};

use crate::i18n::t;
use crate::input::keys::split_hotkey;
use crate::py::pystr;
use crate::ui::overlay::scrollbar;
use crate::ui::richtext;
use crate::ui::settings::theme::{self, icon};

/// 一頁可捲動的內容：細捲軸、`margin` 內距、項目縱向間距 `gap`；`salt` 讓各頁記住各自的捲動位置。
///
/// 捲軸浮在右側內距上、不佔內容寬度，左右空白才會一樣寬；右側內距要比捲軸寬（`scrollbar::WIDTH`）才不會蓋到內容。
pub(super) fn scroll_page<R>(
    ui: &mut Ui,
    salt: impl AsIdSalt,
    margin: Margin,
    gap: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let style = ui.style().clone();
    thin_scrollbar(ui);
    // 捲軸貼齊上下邊時，滑塊捲到頭會壓在旁邊的分隔線上
    let bar = ui
        .available_rect_before_wrap()
        .shrink2(vec2(0.0, BAR_INSET));
    let key = ui.scope_id().with(("scroll_page_top", &salt));
    let mut area = ScrollArea::vertical()
        .id_salt(&salt)
        .auto_shrink([false, false])
        .scroll_bar_rect(bar);
    if let Some(anchor) = ui.data(|d| d.get_temp::<TopAnchor>(key))
        && anchor.pending > 0
    {
        area = area.vertical_scroll_offset(anchor.offset);
    }
    let spans = Id::unique(CARD_SPANS);
    ui.data_mut(|d| d.insert_temp(spans, Some(Vec::<Rangef>::new())));
    let output = area.show(ui, |ui| {
        ui.set_style(style);
        let origin = ui.max_rect().top();
        let inner = Frame::new()
            .inner_margin(margin)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = gap;
                add(ui)
            })
            .inner;
        (origin, inner)
    });
    let cards = ui
        .data_mut(|d| {
            d.get_temp_mut_or_default::<Option<Vec<Rangef>>>(spans)
                .take()
        })
        .unwrap_or_default();
    let (origin, inner) = output.inner;
    keep_top_in_place(ui, key, output.inner_rect, origin, &cards);
    inner
}

/// `scroll_page` 收集卡片上下緣的暫存 Id：捲動頁內的 `card()` 會把自己的範圍記進去。
const CARD_SPANS: &str = "scroll_page_card_spans";

/// 可見範圍頂端落在第幾張卡片的幾成處（超過 1 表示在卡片下方的間距裡）；`offset` 是取錨點時的捲動位置，`pending` 大於 0 時則是下一輪要捲到的位置。
#[derive(Clone, Copy)]
struct TopAnchor {
    width: f32,
    card: usize,
    fraction: f32,
    offset: f32,
    pending: u8,
}

/// 改寬度後最多校正幾輪：設定列要重排好幾輪才定，捲到底被夾住時也不會一直重畫。
const ANCHOR_RETRIES: u8 = 8;

/// 改寬度時內文重新換行、高度跟著變，捲動位置照舊像素不動的話畫面內容會跑掉；改把頂端換算回同一張卡片的同一處，版面排定、位置也對上才停。
///
/// 連續改寬度時沿用最初的錨點，來回拉才不會累積誤差；使用者自己捲動後才重取。`origin` 是這一幀內容實際排版的頂端（平滑捲動途中捲動狀態會先往前走）。
fn keep_top_in_place(ui: &Ui, key: Id, viewport: Rect, origin: f32, cards: &[Rangef]) {
    let width = viewport.width();
    let offset = viewport.top() - origin;
    let span = |i: usize| cards.get(i).map(|s| (s.min - origin, s.span()));
    let anchor = match ui.data(|d| d.get_temp::<TopAnchor>(key)) {
        Some(a) if a.width != width || a.pending > 0 => span(a.card).map(|(top, height)| {
            let target = top + a.fraction * height;
            let aligned = (target - offset).abs() < 0.5;
            // 這一輪還有元件要求重排（列高還在變）就不算排定
            let settled = a.width == width && !ui.ctx().output(|o| o.requested_discard());
            let pending = if a.width == width {
                a.pending - 1
            } else {
                ANCHOR_RETRIES
            };
            if pending == 0 || (settled && aligned) {
                return TopAnchor {
                    width,
                    offset,
                    pending: 0,
                    ..a
                };
            }
            if aligned {
                ui.ctx().request_repaint();
            } else {
                crate::ui::relayout(ui.ctx(), "scroll page reflowed");
            }
            TopAnchor {
                width,
                offset: target,
                pending,
                ..a
            }
        }),
        Some(a) if (a.offset - offset).abs() < 0.5 => Some(a),
        _ => None,
    };
    // 卡片按畫完的順序記錄；取頂端在可見範圍上緣以上、最靠下的那張（巢狀時就是內層）
    let anchor = anchor.or_else(|| {
        (0..cards.len())
            .filter_map(|i| span(i).map(|(top, height)| (i, top, height)))
            .filter(|&(_, top, height)| top <= offset && height > 0.0)
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(card, top, height)| TopAnchor {
                width,
                card,
                fraction: (offset - top) / height,
                offset,
                pending: 0,
            })
    });
    ui.data_mut(|d| match anchor {
        Some(anchor) => {
            d.insert_temp(key, anchor);
        }
        None => d.remove::<TopAnchor>(key),
    });
}

/// 捲軸軌道上下各縮進的距離。
const BAR_INSET: f32 = 6.0;

/// 列裡固定寬 `width`、一行控制項高的格子，內容垂直置中；內容比較窄也佔滿，同一欄的各列才對得齊。
///
/// 格子可能換行時放在 `horizontal_top` 裡：置中的列長高後，排在後面的格子會被放到列高中間。
pub(super) fn fixed_cell<R>(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    // 高度不能取剩餘高度：horizontal_top 的剩餘高度是整個捲動區
    let size = vec2(width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(width);
        add(ui)
    })
    .inner
}

/// 長列表只畫可見範圍上下各一屏內的列，其餘依上次量到的高度留白，外層捲軸照常運作。
///
/// 多留一屏是為了讓 Tab 跳到的下一列已經畫出來、拿得到焦點。畫面外列的高度要捲回來才會重量，
/// 期間換行或提示增減時捲軸會小跳一下；聚焦的列被捲到一屏以外時不畫，egui 會清掉它的焦點。
#[derive(Default)]
pub(super) struct LazyRows {
    heights: Vec<f32>,
}

impl LazyRows {
    /// 第 `i` 列；還沒量過的列先當作 `estimate` 高。
    pub(super) fn row(&mut self, ui: &mut Ui, i: usize, estimate: f32, add: impl FnOnce(&mut Ui)) {
        if self.heights.len() <= i {
            self.heights.resize(i + 1, estimate);
        }
        let top = ui.cursor().top();
        let clip = ui.clip_rect();
        let margin = clip.height();
        if top + self.heights[i] < clip.top() - margin || top > clip.bottom() + margin {
            ui.allocate_space(vec2(0.0, self.heights[i]));
            return;
        }
        self.heights[i] = ui.scope(add).response.rect.height();
    }

    /// 刪掉第 `i` 列後，讓下面各列沿用自己量到的高度。
    pub(super) fn remove(&mut self, i: usize) {
        if i < self.heights.len() {
            self.heights.remove(i);
        }
    }

    pub(super) fn clear(&mut self) {
        self.heights.clear();
    }
}

/// 捲軸改成 overlay 那種細滑塊、透明軌道，浮在內容上、不佔寬度。內容要在捲動區裡把樣式換回來。
fn thin_scrollbar(ui: &mut Ui) {
    let style = ui.style_mut();
    // 浮動捲軸預設閒置時隱形、滑過才變寬；這裡維持常駐、固定寬
    style.spacing.scroll = ScrollStyle {
        floating: true,
        bar_width: scrollbar::WIDTH,
        floating_width: scrollbar::WIDTH,
        handle_min_length: scrollbar::MIN_THUMB as f32,
        bar_inner_margin: 2.0,
        bar_outer_margin: 2.0,
        dormant_handle_opacity: 1.0,
        active_handle_opacity: 1.0,
        interact_handle_opacity: 1.0,
        ..ScrollStyle::solid()
    };
    let visuals = &mut style.visuals;
    visuals.extreme_bg_color = Color32::TRANSPARENT;
    let widgets = &mut visuals.widgets;
    for (state, color) in [
        (&mut widgets.inactive, scrollbar::THUMB),
        (&mut widgets.hovered, scrollbar::THUMB_HOVER),
        (&mut widgets.active, scrollbar::THUMB_HOVER),
    ] {
        state.bg_fill = color;
        state.corner_radius = CornerRadius::same(4);
    }
}

/// 聚焦時在元件外畫一圈 `ACCENT` 外框。
pub(super) fn focus_ring(ui: &Ui, response: &Response, radius: u8) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            CornerRadius::same(radius.saturating_add(2)),
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Outside,
        );
    }
}

/// 畫一個圖示字，置中在 `size` 寬、`text_font` 一行高的框裡（不產生無障礙節點，旁邊的文字就是它的意思）。
///
/// 放在一段文字前面、靠上對齊時，圖示就與文字的第一行垂直置中；圖示字型的行高與文字字型不同，不能用正方形的框。
pub(super) fn glyph(ui: &mut Ui, glyph: char, size: f32, color: Color32, text_font: &FontId) {
    let line = ui.fonts_mut(|f| f.row_height(text_font));
    let (rect, _) = ui.allocate_exact_size(vec2(size, line.max(size)), Sense::hover());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        theme::icons(size),
        color,
    );
}

const ROW_LABEL_TAG: &str = "settings_row_label";

/// 在 `setting_row` 的控制項裡時，用那一列的名稱當無障礙名稱；否則交給呼叫端命名。
pub(super) fn name_by_row(ui: &Ui, response: Response) -> Response {
    let row_label = ui
        .stack()
        .iter()
        .find_map(|frame| frame.tags().get_downcast::<Id>(ROW_LABEL_TAG).copied());
    match row_label {
        Some(label) => response.labelled_by(label),
        None => response,
    }
}

/// `add` 裡的開關、下拉以 `label` 這個元件當無障礙名稱（同 `setting_row` 的控制項）。
pub(super) fn named_by<R>(ui: &mut Ui, label: Id, add: impl FnOnce(&mut Ui) -> R) -> R {
    let info = UiStackInfo::default().with_tag_value(ROW_LABEL_TAG, label);
    ui.scope_builder(UiBuilder::new().ui_stack_info(info), add)
        .inner
}

/// 用 `richtext::show` 顯示一段可含連結、可反白複製的文字，字級 `size`。
pub(super) fn rich(ui: &mut Ui, text: &str, size: f32, color: Color32) {
    ui.scope(|ui| {
        ui.style_mut().override_font_id = Some(FontId::proportional(size));
        // 換行排版的每一列至少 `interact_size.y` 高，設定介面把它拉到控制項高 32：
        // 不歸零的話一行字會置中在 32 高的列裡，比前面的圖示低、行距也被撐大
        ui.spacing_mut().interact_size.y = 0.0;
        richtext::show(ui, text, color, true);
    });
}

/// 下拉彈出層的樣式：設定介面的樣式，清單項目間距固定（不受下拉所在版面的 `item_spacing` 影響）。
pub(super) fn popup_style(ui: &Ui) -> Style {
    let mut style = (**ui.style()).clone();
    style.spacing.item_spacing.y = theme::POPUP_ITEM_GAP;
    style
}

/// 下拉右側的箭頭，畫在距控制項右緣 `CHEVRON_INSET` 處。
pub(super) fn paint_chevron(ui: &Ui, center: Pos2) {
    ui.painter().text(
        center,
        Align2::CENTER_CENTER,
        icon::EXPAND,
        theme::icons(10.0),
        theme::TEXT_SECONDARY,
    );
}

/// 設定介面的唯讀下拉：彈出層用 `popup_style`，箭頭與可輸入的下拉（`fields::editable_combo`）相同。
pub(super) fn combo_box<'a>(ui: &Ui, id_salt: impl AsIdSalt) -> ComboBox<'a> {
    ComboBox::from_id_salt(id_salt)
        .truncate()
        .popup_style(StyleModifier::from(popup_style(ui)))
        .icon(|ui: &Ui, rect: Rect, _: &WidgetVisuals, _| {
            // egui 把圖示放在右內距之內；換算回控制項右緣
            let right = rect.right() + ui.spacing().button_padding.x;
            paint_chevron(ui, pos2(right - theme::CHEVRON_INSET, rect.center().y));
        })
}

/// 下拉框的選取文字被截斷時，滑鼠移上去顯示完整文字；`leading` 是文字前圖示佔的寬度。
pub(super) fn full_text_tip(ui: &Ui, response: &Response, text: &str, leading: f32) {
    let s = ui.spacing();
    let room =
        response.rect.width() - 2.0 * s.button_padding.x - s.icon_width - s.icon_spacing - leading;
    // 下拉框的文字實際以內文字型排版，不是按鈕字型
    let font = TextStyle::Body.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, Color32::PLACEHOLDER);
    if galley.size().x > room {
        hover_tip(ui, response, text);
    }
}

/// 紅字錯誤原文，下方隔 8 px 放〔重試〕；回傳是否按了重試。
pub(super) fn error_with_retry(ui: &mut Ui, error: &str) -> bool {
    ui.vertical(|ui| {
        // 對話框內文的項目間距是 0，這裡自己定
        ui.spacing_mut().item_spacing.y = 8.0;
        ui.add(Label::new(RichText::new(error).color(theme::ERROR)).wrap());
        secondary_button(ui, &t("local.dialog.retry", &[])).clicked()
    })
    .inner
}

/// 第一項是說明色 `none` 的下拉，其後是 `(值, 顯示文字)`；回傳這一幀選到的值，`Some(None)` 是選了 `none`。
///
/// 在 `setting_row` 裡時以那一列的名稱當無障礙名稱。
pub(super) fn optional_combo(
    ui: &mut Ui,
    salt: impl AsIdSalt,
    selected: String,
    none: &str,
    options: &[(String, String)],
    current: Option<&str>,
) -> Option<Option<String>> {
    let mut chosen = None;
    let combo = combo_box(ui, salt)
        .selected_text(selected.clone())
        .show_ui(ui, |ui| {
            let muted = RichText::new(none).color(theme::TEXT_SECONDARY);
            if ui.selectable_label(current.is_none(), muted).clicked() {
                chosen = Some(None);
            }
            for (value, label) in options {
                if ui
                    .selectable_label(current == Some(value.as_str()), label)
                    .clicked()
                {
                    chosen = Some(Some(value.clone()));
                }
            }
        });
    let response = name_by_row(ui, combo.response);
    full_text_tip(ui, &response, &selected, 0.0);
    focus_ring(ui, &response, theme::CONTROL_RADIUS);
    chosen
}

/// 在水平列裡放一欄由上往下的內容，整欄與列垂直置中；高度取上一幀以 `id` 量到的值，變了就重排一次。
pub(super) fn centered_column<R>(
    ui: &mut Ui,
    id: Id,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    let height: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(0.0);
    let shown = ui.allocate_ui_with_layout(vec2(width, height), Layout::top_down(Align::Min), add);
    let used = shown.response.rect.height();
    if (used - height).abs() > 0.5 {
        ui.data_mut(|d| d.insert_temp(id, used));
        crate::ui::relayout(ui.ctx(), "centered column resized");
    }
    shown.inner
}

/// 設定視窗與術語表編輯畫面共用的底部按鈕列：`errors` 非空時左側是提示框，否則畫 `idle`；右側〔取消〕〔儲存〕。
///
/// 回傳（取消，儲存）是否按下。
pub(super) fn footer_bar(
    ui: &mut Ui,
    buttons: Id,
    errors: &[String],
    idle: impl FnOnce(&mut Ui),
) -> (bool, bool) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if errors.is_empty() {
            idle(ui);
        } else {
            let room = ui.available_width() - right_aligned_width(ui, buttons) - 16.0;
            ui.scope(|ui| {
                ui.set_max_width(room.max(120.0));
                callout(ui, &t("dialog.incomplete_title", &[]), errors);
            });
        }
        right_aligned(ui, buttons, |ui| {
            let cancel = secondary_button(ui, &t("button.cancel", &[])).clicked();
            let save = primary_button(ui, &t("button.save", &[])).clicked();
            (cancel, save)
        })
    })
    .inner
}

/// 把 `add` 加入的元件推到這一列的右緣；元件依加入順序由左往右排，Tab 順序與畫面一致。
///
/// 寬度取上一幀以 `id` 量到的值（`right_aligned_width`）排版，變了就重排一次（`crate::ui::relayout`）。
pub(super) fn right_aligned<R>(ui: &mut Ui, id: Id, add: impl FnOnce(&mut Ui) -> R) -> R {
    let width = right_aligned_width(ui, id);
    ui.add_space((ui.available_width() - width).max(0.0));
    let shown = ui.scope(add);
    let used = shown.response.rect.width();
    if (used - width).abs() > 0.5 {
        ui.data_mut(|d| d.insert_temp(id, used));
        crate::ui::relayout(ui.ctx(), "right-aligned row resized");
    }
    shown.inner
}

const ROW_GROUP_TAG: &str = "settings_row_group";

/// 一組 `text_with_controls` 的列（例如一份模型清單）：任一列放不下就整組換成兩層，同一份清單的排法才一致。
pub(super) fn row_group<R>(ui: &mut Ui, id: Id, add: impl FnOnce(&mut Ui) -> R) -> R {
    let stacked = ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    let narrow = id.with("narrow");
    ui.data_mut(|d| d.insert_temp(narrow, false));
    let tag = UiStackInfo::default().with_tag_value(ROW_GROUP_TAG, (id, stacked));
    let inner = ui
        .scope_builder(UiBuilder::new().ui_stack_info(tag), add)
        .inner;
    let now = ui.data(|d| d.get_temp::<bool>(narrow)).unwrap_or(false);
    if now != stacked {
        ui.data_mut(|d| d.insert_temp(id, now));
        crate::ui::relayout(ui.ctx(), "row group restacked");
    }
    inner
}

/// 清單列（模型、repo）的名稱至少留這麼寬：再窄名稱就截得認不出來，改成兩層讓名稱完整顯示。
const MIN_NAME_WIDTH: f32 = 200.0;

/// 一列：左邊文字、右邊靠右的控制項。文字剩不到 `MIN_NAME_WIDTH` 時改成兩層，控制項換到文字下方靠右，
/// 不硬撐出容器（窄視窗、縮小的設定視窗）；在 `row_group` 裡時跟整組一起換。
pub(super) fn text_with_controls<A, B>(
    ui: &mut Ui,
    id: Id,
    text: impl FnOnce(&mut Ui) -> A,
    controls: impl FnOnce(&mut Ui) -> B,
) -> (A, B) {
    let room = ui.available_width() - right_aligned_width(ui, id) - 12.0;
    let fits = room >= MIN_NAME_WIDTH;
    let group = ui.stack().iter().find_map(|frame| {
        frame
            .tags()
            .get_downcast::<(Id, bool)>(ROW_GROUP_TAG)
            .copied()
    });
    let stacked = match group {
        Some((group, stacked)) => {
            if !fits {
                ui.data_mut(|d| d.insert_temp(group.with("narrow"), true));
            }
            stacked
        }
        None => !fits,
    };
    if !stacked {
        return ui
            .horizontal(|ui| {
                let a = ui.allocate_ui(vec2(room.max(0.0), 0.0), text).inner;
                (a, right_aligned(ui, id, controls))
            })
            .inner;
    }
    let a = text(ui);
    ui.add_space(STACK_GAP);
    let b = ui.horizontal(|ui| right_aligned(ui, id, controls)).inner;
    (a, b)
}

/// `right_aligned` 上一幀量到的寬度；還沒量過是 0。
pub(super) fn right_aligned_width(ui: &Ui, id: Id) -> f32 {
    ui.data(|d| d.get_temp(id)).unwrap_or(0.0)
}

/// 卡片：圓角深底加外框，內容占滿可用寬度，內部列與列之間不留空。
pub fn card<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let frame = Frame::new()
        .fill(theme::CARD_BG)
        .stroke(Stroke::new(1.0, theme::CARD_BORDER))
        .corner_radius(theme::CARD_RADIUS);
    let background = ui.painter().add(Shape::Noop);
    let max = ui.available_rect_before_wrap() - frame.total_margin();
    let mut content = ui.new_child(
        UiBuilder::new()
            .ui_stack_info(UiStackInfo::new(UiKind::Frame).with_frame(frame))
            .max_rect(max),
    );
    content.set_width(max.width());
    content.spacing_mut().item_spacing.y = 0.0;
    let inner = add_contents(&mut content);
    // 內文排版的捨入誤差會把內容撐寬零點幾 px，外框寬固定取可用寬，不跟著變寬
    let mut rect = content.min_rect();
    rect.max.x = max.max.x;
    ui.painter().set(background, frame.paint(rect));
    let outer = frame.outer_rect(rect);
    ui.allocate_rect(outer, Sense::hover());
    ui.data_mut(|d| {
        if let Some(spans) =
            d.get_temp_mut_or_default::<Option<Vec<Rangef>>>(Id::unique(CARD_SPANS))
        {
            spans.push(outer.y_range());
        }
    });
    inner
}

/// 清單卡片的無障礙名稱：名稱後接標記，以 ` · ` 分隔。
pub fn card_label(name: &str, badges: &[String]) -> String {
    if badges.is_empty() {
        name.to_owned()
    } else {
        format!("{name}\u{3000}{}", badges.join(" · "))
    }
}

/// 清單卡片名稱列下方的那一行。
pub(super) enum CardHint<'a> {
    /// 說明色、太長截斷；空字串就不留那一行。
    Plain(&'a str),
    /// 指定顏色、太長換行，例如伺服器回的錯誤原文。
    Wrapped(&'a str, Color32),
}

/// 清單卡片（服務、術語表、帳號）：`leading` 畫前置圖示，接著是名稱列（名稱後接 `badges`）與 `hint`，`buttons` 加入的按鈕靠右；整張以 `card_label` 為群組名。
///
/// `buttons_id` 是右側按鈕列量寬度用的 Id，每張卡片要不同。
pub(super) fn list_card<R>(
    ui: &mut Ui,
    buttons_id: Id,
    leading: impl FnOnce(&mut Ui),
    name: &str,
    badges: &[String],
    hint: CardHint,
    buttons: impl FnOnce(&mut Ui) -> R,
) -> R {
    card(ui, |ui| {
        let inner = Frame::new()
            .inner_margin(Margin::symmetric(16, 12))
            .show(ui, |ui| {
                let name_font = theme::bold(theme::TEXT_SIZE);
                let pill_font = FontId::proportional(11.5);
                let hint_font = FontId::proportional(theme::HINT_SIZE);
                let (name_h, pill_h, hint_h) = ui.fonts_mut(|f| {
                    (
                        f.row_height(&name_font),
                        f.row_height(&pill_font),
                        f.row_height(&hint_font),
                    )
                });
                let name_h = name_h.max(pill_h + 2.0);
                // 換行的行數要排過才知道，先用上一幀量到的高度
                let wrapped_id = buttons_id.with("wrapped_hint");
                let hint_h = match hint {
                    CardHint::Plain("") => 0.0,
                    CardHint::Plain(_) => 3.0 + hint_h,
                    CardHint::Wrapped(..) => {
                        3.0 + ui.data(|d| d.get_temp(wrapped_id)).unwrap_or(hint_h)
                    }
                };
                let column_h = name_h + hint_h;
                let size = vec2(ui.available_width(), column_h.max(theme::CONTROL_HEIGHT));
                ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    leading(ui);
                    let reserved = right_aligned_width(ui, buttons_id);
                    let text_width = (ui.available_width() - reserved - 16.0).max(24.0);
                    let (column, _) =
                        ui.allocate_exact_size(vec2(text_width, size.y), Sense::hover());
                    let layout = UiBuilder::new()
                        .max_rect(column)
                        .layout(Layout::top_down(Align::Min));
                    // 不經父層配置空間：標記太多時截掉，不可把按鈕擠出卡片
                    let mut text = ui.new_child(layout);
                    text.shrink_clip_rect(column);
                    text.spacing_mut().item_spacing.y = 3.0;
                    text.add_space((size.y - column_h) / 2.0);
                    name_line(&mut text, name, badges, name_font, name_h);
                    match hint {
                        CardHint::Plain("") => {}
                        CardHint::Plain(hint) => {
                            text.add(
                                Label::new(
                                    RichText::new(hint)
                                        .font(hint_font)
                                        .color(theme::TEXT_SECONDARY),
                                )
                                .truncate(),
                            );
                        }
                        CardHint::Wrapped(hint, color) => {
                            let label = RichText::new(hint).font(hint_font).color(color);
                            let used = text.add(Label::new(label).wrap()).rect.height();
                            if (used + 3.0 - hint_h).abs() > 0.5 {
                                ui.data_mut(|d| d.insert_temp(wrapped_id, used));
                                crate::ui::relayout(ui.ctx(), "list card hint rewrapped");
                            }
                        }
                    }
                    right_aligned(ui, buttons_id, |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        buttons(ui)
                    })
                })
                .inner
            })
            .inner;
        name_card(ui, card_label(name, badges));
        inner
    })
}

/// 整張卡片是一個以 `label` 為名的群組，螢幕報讀一次念完名稱與標記。
fn name_card(ui: &Ui, label: String) {
    let rect = ui.min_rect();
    ui.ctx().accesskit_node_builder(ui.unique_id(), |node| {
        node.set_role(Role::Group);
        node.set_label(label);
        node.set_bounds(eframe::egui::accesskit::Rect {
            x0: rect.min.x.into(),
            y0: rect.min.y.into(),
            x1: rect.max.x.into(),
            y1: rect.max.y.into(),
        });
    });
}

/// 清單卡片的名稱列：名稱（太長就截斷）後接標記。
fn name_line(ui: &mut Ui, name: &str, badges: &[String], font: FontId, height: f32) {
    let size = vec2(ui.available_width(), height);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let pill_font = FontId::proportional(11.5);
        let pills: f32 = badges
            .iter()
            .map(|b| {
                let galley =
                    ui.painter()
                        .layout_no_wrap(b.clone(), pill_font.clone(), theme::PILL_TEXT);
                galley.size().x + 16.0 + 8.0
            })
            .sum();
        let room = (ui.available_width() - pills).max(24.0);
        ui.scope(|ui| {
            ui.set_max_width(room);
            ui.add(Label::new(RichText::new(name).font(font)).truncate());
        });
        for badge in badges {
            pill(ui, badge);
        }
    });
}

/// 資料載入中的佔位：`width`×`height` 的圓角色塊，亮度緩慢起伏；無障礙名稱為「載入中」。
pub(super) fn skeleton(ui: &mut Ui, width: f32, height: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let label = crate::i18n::t("local.loading", &[]);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, ui.is_enabled(), &label));
    if ui.is_rect_visible(rect) {
        let time = ui.input(|i| i.time);
        let phase = ((time * std::f64::consts::TAU / SKELETON_PERIOD).sin() * 0.5 + 0.5) as f32;
        let color = theme::CONTROL_BG.lerp_to_gamma(theme::CONTROL_BORDER, phase);
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::CONTROL_RADIUS), color);
        ui.ctx().request_repaint();
    }
    response
}

/// 小字說明，可換行。
pub(super) fn hint(ui: &mut Ui, text: &str, color: Color32) {
    let text = RichText::new(text).size(theme::HINT_SIZE).color(color);
    ui.add(Label::new(text).wrap());
}

/// 列與列之間的分隔線，畫在游標所在高度、橫跨整個可用寬度。
pub(super) fn separator(ui: &Ui) {
    let y = ui.cursor().top();
    ui.painter().hline(
        ui.max_rect().x_range(),
        y,
        Stroke::new(1.0, theme::CARD_BORDER),
    );
}

/// 細進度條：圓角軌道上以強調色填滿 `fraction`（0–1），變動時平滑移過去。
pub(super) fn progress_bar(ui: &mut Ui, fraction: f32, width: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(width, PROGRESS_HEIGHT), Sense::hover());
    let fraction = fraction.clamp(0.0, 1.0);
    let shown =
        ui.ctx()
            .animate_value_with_time(response.id, fraction, PROGRESS_EASE.as_secs_f32());
    response.widget_info(|| WidgetInfo::new(Role::ProgressIndicator));
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_numeric_value(f64::from(fraction) * 100.0);
    });
    if ui.is_rect_visible(rect) {
        let radius = CornerRadius::same((PROGRESS_HEIGHT / 2.0) as u8);
        let painter = ui.painter();
        painter.rect_filled(rect, radius, theme::CONTROL_BORDER);
        let mut fill = rect;
        fill.set_width(rect.width() * shown);
        if fill.width() > 0.0 {
            painter.rect_filled(fill, radius, theme::ACCENT);
        }
    }
    response
}

/// 細進度條的高度。
const PROGRESS_HEIGHT: f32 = 6.0;
/// 進度條移到新位置的時間：與進度更新間隔相同，移完正好接上下一次。
const PROGRESS_EASE: std::time::Duration = crate::local::PROGRESS_TICK;

/// 佔位亮度起伏一輪的秒數。
const SKELETON_PERIOD: f64 = 1.4;

/// 圓角小標籤（`PILL_BG` 底）。
pub(crate) fn pill(ui: &mut Ui, text: &str) {
    Frame::new()
        .fill(theme::PILL_BG)
        .corner_radius(10)
        .inner_margin(Margin::symmetric(8, 1))
        .show(ui, |ui| {
            ui.add(
                Label::new(
                    RichText::new(text)
                        .font(FontId::proportional(11.5))
                        .color(theme::PILL_TEXT),
                )
                .selectable(false),
            );
        });
}

/// 設定列裡下拉最多占整列寬度的比例。
const MAX_CONTROL_SHARE: f32 = 0.45;
/// 一列的文字至少留這麼寬；控制項（例如長網址、按鈕組）擠到更窄時改成兩層，控制項換到文字下方。
const MIN_LABEL_WIDTH: f32 = 120.0;
/// 換成兩層時上下層的間距。
pub(super) const STACK_GAP: f32 = 6.0;

/// 卡片裡的一列：左邊名稱與說明（說明可含連結），右邊控制項，兩邊垂直置中；不是第一列時上方畫分隔線。
///
/// 開關與 `fields` 的下拉、數值欄放在這裡時以這一列的名稱當無障礙名稱。
/// 控制項的寬高與左欄高度取上一幀量到的值排版，變了就重排一次（`crate::ui::relayout`）。
pub fn setting_row(ui: &mut Ui, label: &str, hint: Option<&str>, control: impl FnOnce(&mut Ui)) {
    labeled_row(ui, label, false, hint_details(hint), control);
}

/// 同 `setting_row`，名稱後接必填星號（[`required_label`]）。
pub fn required_setting_row(
    ui: &mut Ui,
    label: &str,
    hint: Option<&str>,
    control: impl FnOnce(&mut Ui),
) {
    labeled_row(ui, label, true, hint_details(hint), control);
}

/// 同 `setting_row`，但名稱下方的內容由 `details` 自己畫（例如路徑加說明兩行）。
pub fn setting_row_with(
    ui: &mut Ui,
    label: &str,
    details: impl FnOnce(&mut Ui),
    control: impl FnOnce(&mut Ui),
) {
    labeled_row(ui, label, false, details, control);
}

/// 同 `setting_row_with`，名稱後接必填星號（[`required_label`]）。
pub fn required_setting_row_with(
    ui: &mut Ui,
    label: &str,
    details: impl FnOnce(&mut Ui),
    control: impl FnOnce(&mut Ui),
) {
    labeled_row(ui, label, true, details, control);
}

/// 必填欄位的名稱：`text` 後隔四分之一字寬，接同字型、錯誤紅的 `*`。
///
/// 無障礙名稱維持 `text` 原文，螢幕報讀與以名稱找欄位都不會多出星號。
pub fn required_label(ui: &mut Ui, text: RichText) -> Response {
    let plain = text.text().to_owned();
    let mut job = LayoutJob::default();
    text.append_to(
        &mut job,
        ui.style(),
        FontSelection::Default,
        ui.text_valign(),
    );
    let mut star = job.sections[0].format.clone();
    star.color = theme::ERROR;
    // 漢字撐滿字框，星號緊貼會黏在字上
    let gap = star.font_id.size * 0.25;
    job.append("*", gap, star);
    // 漢字後面允許斷行，星號會單獨掉到下一行；落單時讓出星號的寬度重排，帶最後一個字一起換行
    let width = ui.available_width();
    let mut trial = job.clone();
    trial.wrap.max_width = width;
    let galley = ui.fonts_mut(|f| f.layout_job(trial));
    let orphan = galley.rows.len() > 1 && galley.rows.last().is_some_and(|r| r.text() == "*");
    let star_width = galley.rows.last().map_or(0.0, |r| r.rect().width());
    let response = ui
        .scope(|ui| {
            if orphan {
                ui.set_max_width(width - star_width);
            }
            ui.add(Label::new(job).wrap())
        })
        .inner;
    let enabled = ui.is_enabled();
    response.widget_info(|| WidgetInfo::labeled(Role::Label, enabled, &plain));
    response
}

fn hint_details(hint: Option<&str>) -> impl FnOnce(&mut Ui) + '_ {
    move |ui: &mut Ui| {
        if let Some(hint) = hint {
            rich(ui, hint, theme::HINT_SIZE, theme::TEXT_SECONDARY);
        }
    }
}

fn labeled_row(
    ui: &mut Ui,
    label: &str,
    required: bool,
    details: impl FnOnce(&mut Ui),
    control: impl FnOnce(&mut Ui),
) {
    let id = ui.scope_id().with(("setting_row", label));
    let first = ui.cursor().top() <= ui.max_rect().top() + 0.5;
    let (pad_x, pad_y) = theme::ROW_PADDING;
    let inner_min = theme::ROW_MIN_HEIGHT - 2.0 * f32::from(pad_y);
    let row = Frame::new()
        .inner_margin(Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            let width = ui.available_width();
            let (label_h, control_size): (f32, Vec2) = ui
                .data(|d| d.get_temp(id))
                .unwrap_or((inner_min, Vec2::ZERO));
            let gap = f32::from(pad_x);
            let stacked = width - control_size.x - gap < MIN_LABEL_WIDTH;
            let height = if stacked {
                label_h + STACK_GAP + control_size.y
            } else {
                label_h.max(control_size.y)
            };
            let (rect, _) =
                ui.allocate_exact_size(vec2(width, height.max(inner_min)), Sense::hover());
            let (label_rect, control_rect) = if stacked {
                let control_width = control_size.x.min(width);
                (
                    Rect::from_min_size(rect.min, vec2(width, label_h)),
                    Rect::from_min_size(
                        pos2(rect.right() - control_width, rect.bottom() - control_size.y),
                        vec2(control_width, control_size.y),
                    ),
                )
            } else {
                (
                    Rect::from_min_size(
                        pos2(rect.left(), rect.center().y - label_h / 2.0),
                        vec2((width - control_size.x - gap).max(0.0), label_h),
                    ),
                    Rect::from_min_size(
                        pos2(
                            rect.right() - control_size.x,
                            rect.center().y - control_size.y / 2.0,
                        ),
                        control_size,
                    ),
                )
            };
            let label_column = ui.scope_builder(
                UiBuilder::new()
                    .max_rect(label_rect)
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let label_id = if required {
                        required_label(ui, RichText::new(label)).id
                    } else {
                        ui.add(Label::new(label).wrap()).id
                    };
                    details(ui);
                    label_id
                },
            );
            let label_used = label_column.response.rect;
            let control_used = ui
                .scope_builder(
                    UiBuilder::new()
                        .max_rect(control_rect)
                        .layout(Layout::left_to_right(Align::Center))
                        .ui_stack_info(
                            UiStackInfo::default()
                                .with_tag_value(ROW_LABEL_TAG, label_column.inner),
                        ),
                    |ui| {
                        // 並排時量自然寬度；兩層時比整列還寬就換行，不撐出卡片
                        ui.style_mut().wrap_mode = Some(if stacked {
                            TextWrapMode::Wrap
                        } else {
                            TextWrapMode::Extend
                        });
                        // 視窗窄時下拉讓出寬度，名稱與說明才不會被擠成一欄幾個字
                        let spacing = ui.spacing_mut();
                        spacing.combo_width = spacing.combo_width.min(width * MAX_CONTROL_SHARE);
                        control(ui);
                    },
                )
                .response
                .rect;
            let measured = (label_used.height(), control_used.size());
            let moved =
                (measured.0 - label_h).abs() > 0.5 || (measured.1 - control_size).length() > 0.5;
            if moved {
                ui.data_mut(|d| d.insert_temp(id, measured));
                crate::ui::relayout(ui.ctx(), "setting row resized");
            }
        });
    if !first {
        let rect = row.response.rect;
        ui.painter().hline(
            rect.x_range(),
            rect.top(),
            Stroke::new(1.0, theme::CARD_BORDER),
        );
    }
}

/// 40×20 的開關；`label` 只當無障礙名稱（在 `setting_row` 裡改用該列名稱），畫面上的文字由 `setting_row` 畫。
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let (rect, mut response) = ui.allocate_exact_size(theme::TOGGLE_SIZE, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::selected(Role::Switch, ui.is_enabled(), *on, label));
    let response = name_by_row(ui, response);
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let radius = CornerRadius::same((rect.height() / 2.0) as u8);
        let (off_fill, off_border, on_fill) = if response.hovered() {
            (theme::CONTROL_BG, theme::NAV_TEXT, lighter(theme::ACCENT))
        } else {
            (Color32::TRANSPARENT, theme::TEXT_MUTED, theme::ACCENT)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            radius,
            off_fill.lerp_to_gamma(on_fill, t),
            Stroke::new(1.0, off_border.lerp_to_gamma(on_fill, t)),
            StrokeKind::Inside,
        );
        let x = lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
        painter.circle_filled(
            pos2(x, rect.center().y),
            6.0,
            theme::NAV_TEXT.lerp_to_gamma(theme::ON_ACCENT, t),
        );
    }
    focus_ring(ui, &response, 10);
    response
}

/// 按鈕文字旁的圖示：`Leading` 在文字前、`Trailing` 在文字後。
#[derive(Clone, Copy)]
enum Glyph {
    Leading(char),
    Trailing(char),
}

/// 按鈕裡圖示與文字的間距。
const GLYPH_GAP: f32 = 6.0;

/// hover 時亮一階的實心底色（主要、危險按鈕與開著的開關）。
fn lighter(color: Color32) -> Color32 {
    color.lerp_to_gamma(Color32::WHITE, 0.15)
}

/// 自己畫的按鈕：高 `CONTROL_HEIGHT`、內容水平垂直置中；egui 的 `Button` 會依外層 Layout 對齊內容，
/// 在 `Align::Max`／`Align::Min` 的列裡字會貼底或貼頂。
///
/// `fill` 是實心底色（字用粗體），`None` 用控制項的樣式（hover、按下跟 `theme::apply` 的 widgets 一致）；
/// 無障礙名稱只取文字。
fn styled_button(
    ui: &mut Ui,
    text: &str,
    fill: Option<Color32>,
    ink: Color32,
    glyph: Option<Glyph>,
) -> Response {
    let font = match fill {
        Some(_) => theme::bold(theme::CONTROL_TEXT_SIZE),
        None => FontId::proportional(theme::CONTROL_TEXT_SIZE),
    };
    let painter = ui.painter();
    let label = painter.layout_no_wrap(text.to_owned(), font, ink);
    let icon = glyph.map(|g| {
        let (c, size) = match g {
            Glyph::Leading(c) => (c, 12.0),
            Glyph::Trailing(c) => (c, 11.0),
        };
        painter.layout_no_wrap(c.to_string(), theme::icons(size), ink)
    });
    let icon_width = icon.as_ref().map_or(0.0, |g| g.size().x + GLYPH_GAP);
    let content_width = label.size().x + icon_width;
    let padding = ui.spacing().button_padding.x;
    let size = vec2(content_width + 2.0 * padding, theme::CONTROL_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), text));
    if ui.is_rect_visible(rect) {
        let (bg, border) = match fill {
            Some(fill) if response.hovered() || response.is_pointer_button_down_on() => {
                (lighter(fill), lighter(fill))
            }
            Some(fill) => (fill, fill),
            None => {
                let visuals = ui.style().interact(&response);
                (visuals.bg_fill, visuals.bg_stroke.color)
            }
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            theme::CONTROL_RADIUS,
            bg,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        let mut x = rect.center().x - content_width / 2.0;
        let mut put = |galley: Arc<Galley>| {
            let pos = pos2(x, rect.center().y - galley.size().y / 2.0);
            x += galley.size().x + GLYPH_GAP;
            painter.galley(pos, galley, ink);
        };
        match (glyph, icon) {
            (Some(Glyph::Leading(_)), Some(icon)) => {
                put(icon);
                put(label);
            }
            (_, Some(icon)) => {
                put(label);
                put(icon);
            }
            (_, None) => put(label),
        }
    }
    focus_ring(ui, &response, theme::CONTROL_RADIUS);
    response
}

/// 主要按鈕：`ACCENT` 底、粗體深色字。
pub fn primary_button(ui: &mut Ui, text: &str) -> Response {
    styled_button(ui, text, Some(theme::ACCENT), theme::ON_ACCENT, None)
}

/// 主要按鈕，文字後接一個圖示（如〔下一步〕的箭頭）；無障礙名稱只取文字。
pub fn primary_icon_button(ui: &mut Ui, text: &str, glyph: char) -> Response {
    styled_button(
        ui,
        text,
        Some(theme::ACCENT),
        theme::ON_ACCENT,
        Some(Glyph::Trailing(glyph)),
    )
}

/// 主要按鈕，文字前有一個圖示；無障礙名稱只取文字。
pub fn primary_leading_icon_button(ui: &mut Ui, glyph: char, text: &str) -> Response {
    styled_button(
        ui,
        text,
        Some(theme::ACCENT),
        theme::ON_ACCENT,
        Some(Glyph::Leading(glyph)),
    )
}

/// 次要按鈕：控制項底色加外框。
pub fn secondary_button(ui: &mut Ui, text: &str) -> Response {
    styled_button(ui, text, None, theme::TEXT, None)
}

/// 次要按鈕，文字前有一個圖示；無障礙名稱只取文字。
pub fn secondary_icon_button(ui: &mut Ui, glyph: char, text: &str) -> Response {
    styled_button(ui, text, None, theme::TEXT, Some(Glyph::Leading(glyph)))
}

/// 危險操作（刪除確認）按鈕：`DANGER` 底。
pub fn danger_button(ui: &mut Ui, text: &str) -> Response {
    styled_button(ui, text, Some(theme::DANGER), theme::ON_DANGER, None)
}

/// 次要的危險按鈕（清單卡片上的〔刪除〕）：同次要按鈕，字用 `DANGER`。
pub fn danger_secondary_button(ui: &mut Ui, text: &str) -> Response {
    styled_button(ui, text, None, theme::DANGER, None)
}

/// 占滿寬度、高 `height` 的虛線框按鈕（如〔＋ 新增翻譯服務〕）：平時透明，hover／按下時同控制項的樣式。
pub fn dashed_button(ui: &mut Ui, text: &str, height: f32) -> Response {
    let size = vec2(ui.available_width(), height);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), text));
    if ui.is_rect_visible(rect) {
        let (fill, border) = if response.hovered() || response.is_pointer_button_down_on() {
            let visuals = ui.style().interact(&response);
            (visuals.bg_fill, visuals.bg_stroke.color)
        } else {
            (Color32::TRANSPARENT, theme::CONTROL_BORDER)
        };
        let painter = ui.painter();
        painter.rect_filled(rect, theme::CONTROL_RADIUS, fill);
        let edge = rect.shrink(0.5);
        let outline = [
            edge.left_top(),
            edge.right_top(),
            edge.right_bottom(),
            edge.left_bottom(),
            edge.left_top(),
        ];
        painter.extend(Shape::dashed_line(
            &outline,
            Stroke::new(1.0, border),
            4.0,
            3.0,
        ));
        let font = FontId::proportional(theme::CONTROL_TEXT_SIZE);
        let galley = painter.layout_no_wrap(text.to_owned(), font, theme::TEXT);
        let pos = rect.center() - galley.size() / 2.0;
        painter.galley(pos, galley, theme::TEXT);
    }
    focus_ring(ui, &response, theme::CONTROL_RADIUS);
    response
}

/// 只有圖示的方形按鈕；`tooltip` 同時是無障礙名稱。
pub fn icon_button(ui: &mut Ui, glyph: char, tooltip: &str) -> Response {
    icon_button_with(
        ui,
        glyph,
        tooltip,
        theme::CONTROL_HEIGHT,
        theme::CONTROL_BG,
        (theme::TEXT_SECONDARY, theme::TEXT),
    )
}

/// 危險操作的圖示按鈕（如術語表刪列的 ✕）：圖示用 `DANGER`。
pub fn danger_icon_button(ui: &mut Ui, glyph: char, tooltip: &str) -> Response {
    icon_button_with(
        ui,
        glyph,
        tooltip,
        theme::CONTROL_HEIGHT,
        theme::CONTROL_BG,
        (theme::DANGER, lighter(theme::DANGER)),
    )
}

/// 框內圖示按鈕與控制項外框的間距。
pub const INLINE_ICON_INSET: f32 = 4.0;

/// 放在控制項框內的圖示按鈕（例如金鑰欄的顯示切換）：比框矮一圈，hover 底色要和框底分得出來。
pub fn inline_icon_button(ui: &mut Ui, glyph: char, tooltip: &str) -> Response {
    icon_button_with(
        ui,
        glyph,
        tooltip,
        theme::CONTROL_HEIGHT - 2.0 * INLINE_ICON_INSET,
        theme::CONTROL_BORDER,
        (theme::TEXT_SECONDARY, theme::TEXT),
    )
}

/// `ink` 是（平時, hover）的圖示色。
fn icon_button_with(
    ui: &mut Ui,
    glyph: char,
    tooltip: &str,
    size: f32,
    hover_fill: Color32,
    ink: (Color32, Color32),
) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), tooltip));
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered() && ui.is_enabled();
        if hovered {
            ui.painter()
                .rect_filled(rect, theme::CONTROL_RADIUS, hover_fill);
        }
        let color = if hovered { ink.1 } else { ink.0 };
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            theme::icons(12.0),
            color,
        );
    }
    focus_ring(ui, &response, theme::CONTROL_RADIUS);
    hover_tip(ui, &response, tooltip);
    response
}

/// 滑過 `response` 時顯示 `text` 的提示框。
pub(super) fn hover_tip(ui: &Ui, response: &Response, text: &str) {
    // 不用 on_hover_text：提示框的 Ui 從全域樣式建立，要帶上設定視窗自己的樣式
    let mut tip = Tooltip::for_enabled(response);
    tip.popup = tip.popup.style((**ui.style()).clone());
    tip.show(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.label(text);
    });
}

/// 可收合的區塊：整列標題（含說明與箭頭）可點，也能用 Tab 走到、Enter／Space 切換；展開狀態依 `id` 記住。
pub fn collapsible(
    ui: &mut Ui,
    id: Id,
    title: &str,
    hint: Option<&str>,
    default_open: bool,
    body: impl FnOnce(&mut Ui),
) {
    let mut open = ui.data_mut(|d| *d.get_temp_mut_or(id, default_open));
    let (pad_x, pad_y) = theme::ROW_PADDING;
    let (pad_x, pad_y) = (f32::from(pad_x), f32::from(pad_y));
    let chevron = 12.0;
    let width = ui.available_width();
    let text_width = (width - 3.0 * pad_x - chevron).max(0.0);
    let layout = |text: RichText, style: TextStyle| {
        WidgetText::from(text).into_galley(ui, Some(TextWrapMode::Wrap), text_width, style)
    };
    let title_galley = layout(RichText::new(title).color(theme::TEXT), TextStyle::Body);
    let hint_galley = hint.map(|h| {
        layout(
            RichText::new(h).color(theme::TEXT_SECONDARY),
            TextStyle::Small,
        )
    });
    let text_height =
        title_galley.size().y + hint_galley.as_ref().map_or(0.0, |g| 3.0 + g.size().y);
    let height = (text_height + 2.0 * pad_y).max(theme::ROW_MIN_HEIGHT);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let mut response = ui.interact(rect, id.with("header"), Sense::click());
    if response.clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_temp(id, open));
        response.mark_changed();
    }
    response.widget_info(|| WidgetInfo::labeled(Role::DisclosureTriangle, ui.is_enabled(), title));
    ui.ctx()
        .accesskit_node_builder(response.id, |node| node.set_expanded(open));
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let hovered = response.hovered();
        if hovered {
            painter.rect_filled(rect.shrink(1.0), theme::CARD_RADIUS, theme::CONTROL_BG);
        }
        let mut pos = pos2(rect.left() + pad_x, rect.center().y - text_height / 2.0);
        let title_height = title_galley.size().y;
        painter.galley(pos, title_galley, theme::TEXT);
        if let Some(hint_galley) = hint_galley {
            pos.y += title_height + 3.0;
            painter.galley(pos, hint_galley, theme::TEXT_SECONDARY);
        }
        painter.text(
            pos2(rect.right() - pad_x - chevron / 2.0, rect.center().y),
            Align2::CENTER_CENTER,
            if open { icon::COLLAPSE } else { icon::EXPAND },
            theme::icons(chevron),
            if hovered {
                theme::TEXT
            } else {
                theme::TEXT_SECONDARY
            },
        );
        if response.has_focus() {
            painter.rect_stroke(
                rect.shrink(1.0),
                theme::CARD_RADIUS,
                Stroke::new(2.0, theme::ACCENT),
                StrokeKind::Inside,
            );
        }
    }
    if open {
        body(ui);
    }
}

/// 把熱鍵字串依 `split_hotkey` 拆成「段 → 鍵」的按鍵帽文字，每個詞首字母大寫。
pub fn keycaps(hotkey: &str) -> Vec<Vec<String>> {
    let capitalize = |word: &str| {
        let mut chars = word.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(chars).collect::<String>()
        })
    };
    split_hotkey(hotkey)
        .into_iter()
        .filter(|step| step.iter().any(|key| !pystr::strip(key).is_empty()))
        .map(|step| {
            step.into_iter()
                .map(|key| key.split(' ').map(capitalize).collect::<Vec<_>>().join(" "))
                .collect()
        })
        .collect()
}

/// 以按鍵帽顯示熱鍵，鍵之間是 `+`、段之間是 `,`。
pub fn keycap_row(ui: &mut Ui, hotkey: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let separator = |ui: &mut Ui, text: &str| {
            ui.add(
                Label::new(RichText::new(text).size(12.0).color(theme::TEXT_MUTED))
                    .selectable(false),
            );
        };
        for (i, step) in keycaps(hotkey).iter().enumerate() {
            if i > 0 {
                separator(ui, ",");
            }
            for (j, key) in step.iter().enumerate() {
                if j > 0 {
                    separator(ui, "+");
                }
                keycap(ui, key);
            }
        }
    });
}

/// 不換行也不截斷的單行文字排版。
pub(super) fn extended_galley(
    ui: &Ui,
    text: impl Into<WidgetText>,
    style: TextStyle,
) -> Arc<Galley> {
    text.into()
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, style)
}

/// 一個按鍵帽：高 26、左右內距 9，外框 1 寬、底邊 2 寬。
fn keycap(ui: &mut Ui, key: &str) {
    let text = RichText::new(key).size(theme::HINT_SIZE).color(theme::TEXT);
    let galley = extended_galley(ui, text.clone(), TextStyle::Body);
    let (rect, _) = ui.allocate_exact_size(vec2(galley.size().x + 18.0, 26.0), Sense::hover());
    let face = Rect::from_min_max(rect.min + vec2(1.0, 1.0), rect.max - vec2(1.0, 2.0));
    let painter = ui.painter();
    painter.rect_filled(rect, 5, theme::KEYCAP_BORDER);
    painter.rect_filled(face, 4, theme::KEYCAP_BG);
    ui.put(face, Label::new(text).selectable(false));
}

/// `item` 裡第一段與 `query` 相符的位元組範圍：去頭尾空白、不分（ASCII）大小寫；查詢空白時沒有。
pub fn match_range(item: &str, query: &str) -> Option<std::ops::Range<usize>> {
    let keyword = pystr::strip(query).to_ascii_lowercase();
    if keyword.is_empty() {
        return None;
    }
    let start = item.to_ascii_lowercase().find(&keyword)?;
    Some(start..start + keyword.len())
}

/// 清單裡最符合 `query` 的一項：完全相同優先，其次開頭相符，再來是包含；同級取最前面的。
pub fn best_match(models: &[String], query: &str) -> Option<usize> {
    let keyword = pystr::strip(query);
    let rank = |item: &String| match match_range(item, keyword)? {
        range if range.start == 0 && range.end == item.len() => Some(0),
        range if range.start == 0 => Some(1),
        _ => Some(2),
    };
    models
        .iter()
        .enumerate()
        .filter_map(|(i, item)| rank(item).map(|r| (r, i)))
        .min()
        .map(|(_, i)| i)
}

/// 儲存被擋下的提示：警告圖示、粗體標題，下面每個問題一行；占滿可用寬度。
pub fn callout(ui: &mut Ui, title: &str, lines: &[String]) {
    Frame::new()
        .fill(theme::WARN_BG)
        .stroke(Stroke::new(1.0, theme::WARN_BORDER))
        .corner_radius(theme::CARD_RADIUS)
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let title_font = theme::bold(13.0);
                glyph(ui, icon::WARNING, 14.0, theme::WARN_TEXT, &title_font);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.add(Label::new(
                        RichText::new(title)
                            .font(title_font)
                            .color(theme::WARN_TEXT),
                    ));
                    for line in lines {
                        ui.add(Label::new(
                            RichText::new(line).size(13.0).color(theme::WARN_TEXT),
                        ));
                    }
                });
            });
        });
}

/// 一次操作的結果：成功綠字打勾、失敗紅字打叉；文字裡的網址可點。
pub fn outcome(ui: &mut Ui, ok: bool, text: &str) {
    let (mark, color) = if ok {
        (icon::SUCCESS, theme::OK)
    } else {
        (icon::FAILURE, theme::ERROR)
    };
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        glyph(ui, mark, 13.0, color, &FontId::proportional(13.0));
        ui.vertical(|ui| rich(ui, text, 13.0, color));
    });
}
