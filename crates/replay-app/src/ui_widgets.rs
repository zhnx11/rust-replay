use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, Vec2,
};

// ── Medal-inspired Dark Palette tailored for rust-replay (`#FF4D2E`) ────────────────────
pub const BG_BASE: Color32 = Color32::from_rgb(14, 15, 19); // #0E0F13
pub const BG_RAIL: Color32 = Color32::from_rgb(13, 14, 18); // #0D0E12
pub const BG_TOPBAR: Color32 = Color32::from_rgb(17, 18, 22); // #111216
pub const BG_SUBBAR: Color32 = Color32::from_rgb(22, 23, 28); // #16171C
pub const BG_CARD: Color32 = Color32::from_rgb(28, 30, 37); // #1C1E25
pub const BG_ELEVATED: Color32 = Color32::from_rgb(36, 39, 49); // #242731
pub const BG_KEYCAP: Color32 = Color32::from_rgb(34, 37, 46); // #22252E

pub const BORDER_TOPBAR: Color32 = Color32::from_rgba_premultiplied(15, 15, 15, 15); // rgba(255,255,255,0.06)
pub const BORDER_SUBTLE: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 18); // rgba(255,255,255,0.07)
pub const BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(38, 38, 38, 38); // rgba(255,255,255,0.15)

pub const ACCENT_BRAND: Color32 = Color32::from_rgb(255, 77, 46); // #FF4D2E
pub const ACCENT_BRAND_SOFT: Color32 = Color32::from_rgba_premultiplied(32, 10, 6, 32);
pub const ACCENT_RED: Color32 = Color32::from_rgb(239, 68, 68);
pub const ACCENT_GREEN: Color32 = Color32::from_rgb(34, 197, 94);
pub const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(243, 244, 246);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(156, 163, 175);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(107, 114, 128);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Clips,
    Video,
    Audio,
    Settings,
}

pub fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.label(
        RichText::new(title)
            .family(semibold_family())
            .size(19.0)
            .color(TEXT_PRIMARY),
    );
    ui.add_space(2.0);
    ui.label(RichText::new(subtitle).size(12.5).color(TEXT_SECONDARY));
    ui.add_space(14.0);
}

pub fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            add_contents(ui);
        });
}

pub fn card_section_title(ui: &mut egui::Ui, title: &str, hint: Option<&str>) {
    ui.label(
        RichText::new(title)
            .family(semibold_family())
            .size(13.5)
            .color(TEXT_PRIMARY),
    );
    if let Some(h) = hint {
        ui.add_space(1.0);
        ui.label(RichText::new(h).size(11.5).color(TEXT_MUTED));
    }
    ui.add_space(10.0);
}

/// Clean setting row: label + optional muted hint on the left, control widget on the right.
pub fn setting_row(
    ui: &mut egui::Ui,
    title: &str,
    hint: Option<&str>,
    control: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(title).size(13.0).color(TEXT_PRIMARY));
            if let Some(h) = hint {
                ui.label(RichText::new(h).size(11.0).color(TEXT_MUTED));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            control(ui);
        });
    });
}

pub fn setting_divider(ui: &mut egui::Ui) {
    ui.add_space(8.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, BORDER_SUBTLE);
    ui.add_space(8.0);
}

/// Sleek pill toggle switch with brand `#FF4D2E` active track.
pub fn toggle_switch(
    ui: &mut egui::Ui,
    on: &mut bool,
    label: &str,
    strong_label: bool,
) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let desired_size = Vec2::new(36.0, 20.0);
        let (rect, mut resp) = ui.allocate_exact_size(desired_size, Sense::click());
        if resp.clicked() {
            *on = !*on;
            resp.mark_changed();
        }
        let painter = ui.painter();
        let radius = rect.height() * 0.5;
        let track_fill = if *on {
            ACCENT_BRAND
        } else if resp.hovered() {
            Color32::from_rgb(55, 60, 74)
        } else {
            Color32::from_rgb(42, 46, 58)
        };
        painter.rect_filled(rect, CornerRadius::same(radius as u8), track_fill);
        painter.rect_stroke(
            rect,
            CornerRadius::same(radius as u8),
            Stroke::new(
                1.0,
                if *on {
                    Color32::from_rgba_unmultiplied(255, 130, 105, 160)
                } else {
                    BORDER_HOVER
                },
            ),
            StrokeKind::Inside,
        );
        let knob_r = rect.height() * 0.5 - 3.0;
        let knob_x = if *on {
            rect.right() - radius
        } else {
            rect.left() + radius
        };
        painter.circle_filled(Pos2::new(knob_x, rect.center().y), knob_r, Color32::WHITE);

        if !label.is_empty() {
            let mut txt = RichText::new(label)
                .size(if strong_label { 13.5 } else { 12.5 })
                .color(if strong_label {
                    TEXT_PRIMARY
                } else {
                    Color32::from_rgb(218, 222, 230)
                });
            if strong_label {
                txt = txt.family(semibold_family());
            }
            let lbl_resp = ui.add(egui::Label::new(txt).sense(Sense::click()));
            if lbl_resp.clicked() {
                *on = !*on;
                resp.mark_changed();
            }
        }
        resp
    })
    .inner
}

/// Compact mini toggle switch (30x16) for dense lists such as extra audio applications.
pub fn mini_toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(30.0, 16.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let painter = ui.painter();
    let radius = rect.height() * 0.5;
    let track = if *on {
        ACCENT_BRAND
    } else if resp.hovered() {
        Color32::from_rgb(56, 62, 76)
    } else {
        Color32::from_rgb(42, 46, 58)
    };
    painter.rect_filled(rect, CornerRadius::same(radius as u8), track);
    let knob_r = rect.height() * 0.5 - 2.5;
    let knob_x = if *on {
        rect.right() - radius
    } else {
        rect.left() + radius
    };
    painter.circle_filled(Pos2::new(knob_x, rect.center().y), knob_r, Color32::WHITE);
    resp
}

pub fn segmented_container(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_BASE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(3.0, 3.0);
                add_contents(ui);
            });
        });
}

pub fn segment_pill(ui: &mut egui::Ui, selected: bool, label: &str) -> egui::Response {
    let (fill, text_col, stroke) = if selected {
        (
            ACCENT_BRAND,
            Color32::WHITE,
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 150, 130, 120)),
        )
    } else {
        (Color32::TRANSPARENT, TEXT_SECONDARY, Stroke::NONE)
    };
    let mut text = RichText::new(label).size(12.0).color(text_col);
    if selected {
        text = text.family(semibold_family());
    }
    let btn = egui::Button::new(text)
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(6))
        .min_size(Vec2::new(0.0, 26.0));
    ui.add(btn)
}

pub fn preset_chip(
    ui: &mut egui::Ui,
    title: &str,
    sub: &str,
    selected: bool,
    on_click: impl FnOnce(),
) {
    let fill = if selected {
        ACCENT_BRAND_SOFT
    } else {
        BG_SUBBAR
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT_BRAND)
    } else {
        Stroke::new(1.0, BORDER_SUBTLE)
    };

    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new(title)
                    .family(semibold_family())
                    .size(13.0)
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(2.0);
            ui.label(RichText::new(sub).size(11.5).color(TEXT_SECONDARY));
        })
        .response
        .interact(Sense::click());

    if resp.clicked() {
        on_click();
    }
}

pub fn mode_card(
    ui: &mut egui::Ui,
    selected: bool,
    title: &str,
    description: &str,
    on_click: impl FnOnce(),
) {
    let fill = if selected {
        ACCENT_BRAND_SOFT
    } else {
        BG_SUBBAR
    };
    let stroke = if selected {
        Stroke::new(1.5, ACCENT_BRAND)
    } else {
        Stroke::new(1.0, BORDER_SUBTLE)
    };

    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                let p = ui.painter();
                p.circle_stroke(
                    dot_rect.center(),
                    6.0,
                    Stroke::new(1.5, if selected { ACCENT_BRAND } else { TEXT_MUTED }),
                );
                if selected {
                    p.circle_filled(dot_rect.center(), 3.2, ACCENT_BRAND);
                }

                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(title)
                            .family(semibold_family())
                            .size(13.0)
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(RichText::new(description).size(11.5).color(TEXT_SECONDARY));
                });
            });
        })
        .response
        .interact(Sense::click());

    if resp.clicked() {
        on_click();
    }
}

/// Renders Medal-style keyboard keycap pills (`[Alt] [F10]`) inside a clickable top-bar action button.
pub fn topbar_hotkey_action(
    ui: &mut egui::Ui,
    hotkey_spec: &str,
    label: &str,
    active_highlight: bool,
    enabled: bool,
) -> egui::Response {
    let parts: Vec<&str> = hotkey_spec
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let key_font = FontId::new(10.5, semibold_family());
    let label_font = FontId::proportional(12.0);
    let painter = ui.painter();

    let key_galleys: Vec<_> = parts
        .iter()
        .map(|k| painter.layout_no_wrap(k.to_ascii_uppercase(), key_font.clone(), TEXT_PRIMARY))
        .collect();
    let label_galley = painter.layout_no_wrap(
        label.to_string(),
        label_font,
        if active_highlight {
            Color32::WHITE
        } else if enabled {
            TEXT_SECONDARY
        } else {
            TEXT_MUTED
        },
    );

    let keys_w: f32 = key_galleys
        .iter()
        .map(|g| (g.size().x + 11.0).max(22.0))
        .sum::<f32>()
        + (key_galleys.len().saturating_sub(1) as f32) * 3.0;
    let total_w = 8.0 + keys_w + 7.0 + label_galley.size().x + 10.0;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, 27.0), sense);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = enabled && resp.hovered();
        let bg = if active_highlight {
            Color32::from_rgba_unmultiplied(239, 68, 68, 42)
        } else if hovered {
            BG_ELEVATED
        } else {
            Color32::TRANSPARENT
        };
        let border = if active_highlight {
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(239, 68, 68, 160))
        } else if hovered {
            Stroke::new(1.0, BORDER_HOVER)
        } else {
            Stroke::NONE
        };
        if bg != Color32::TRANSPARENT || border != Stroke::NONE {
            p.rect_filled(rect, CornerRadius::same(6), bg);
            p.rect_stroke(rect, CornerRadius::same(6), border, StrokeKind::Inside);
        }

        let mut x = rect.left() + 8.0;
        for g in key_galleys {
            let kw = (g.size().x + 11.0).max(22.0);
            let krect = Rect::from_min_size(Pos2::new(x, rect.center().y - 9.5), Vec2::new(kw, 19.0));
            let kfill = if active_highlight {
                Color32::from_rgb(185, 38, 38)
            } else if hovered {
                Color32::from_rgb(46, 50, 62)
            } else {
                BG_KEYCAP
            };
            p.rect_filled(krect, CornerRadius::same(4), kfill);
            p.rect_stroke(
                krect,
                CornerRadius::same(4),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 28)),
                StrokeKind::Inside,
            );
            let tpos = Pos2::new(
                krect.center().x - g.size().x * 0.5,
                krect.center().y - g.size().y * 0.5,
            );
            p.galley(tpos, g, if enabled { TEXT_PRIMARY } else { TEXT_MUTED });
            x += kw + 3.0;
        }

        let lpos = Pos2::new(
            x + 4.0,
            rect.center().y - label_galley.size().y * 0.5,
        );
        let lcol = if active_highlight {
            Color32::from_rgb(254, 202, 202)
        } else if hovered {
            TEXT_PRIMARY
        } else if enabled {
            TEXT_SECONDARY
        } else {
            TEXT_MUTED
        };
        p.galley(lpos, label_galley, lcol);
    }

    resp
}

/// Keycap-styled hotkey rebind button (`[ Alt ] + [ F10 ]`) for Settings.
pub fn hotkey_keycap_bind_button(
    ui: &mut egui::Ui,
    current_hotkey: &str,
    empty_placeholder: Option<&str>,
    is_recording: bool,
    on_start: impl FnOnce(),
) {
    if is_recording {
        let btn = egui::Button::new(
            RichText::new("Нажмите клавиши... (Esc)")
                .family(semibold_family())
                .size(12.0)
                .color(Color32::WHITE),
        )
        .fill(Color32::from_rgba_unmultiplied(255, 77, 46, 55))
        .stroke(Stroke::new(1.5, ACCENT_BRAND))
        .corner_radius(CornerRadius::same(7))
        .min_size(Vec2::new(190.0, 29.0));
        if ui.add(btn).clicked() {
            on_start();
        }
        return;
    }

    let trimmed = current_hotkey.trim();
    if trimmed.is_empty() {
        let ph = empty_placeholder.unwrap_or("Не назначен");
        let btn = egui::Button::new(RichText::new(ph).size(12.0).color(TEXT_MUTED))
            .fill(BG_SUBBAR)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(7))
            .min_size(Vec2::new(170.0, 29.0));
        if ui.add(btn).clicked() {
            on_start();
        }
        return;
    }

    let parts: Vec<&str> = trimmed
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let key_font = FontId::new(11.5, semibold_family());
    let plus_font = FontId::proportional(11.0);
    let painter = ui.painter();

    let galleys: Vec<_> = parts
        .iter()
        .map(|p| painter.layout_no_wrap(p.to_string(), key_font.clone(), TEXT_PRIMARY))
        .collect();
    let plus_w = 14.0f32;
    let inner_w: f32 = galleys
        .iter()
        .map(|g| (g.size().x + 14.0).max(28.0))
        .sum::<f32>()
        + (galleys.len().saturating_sub(1) as f32) * plus_w;

    let (rect, resp) = ui.allocate_exact_size(Vec2::new((inner_w + 16.0).max(110.0), 30.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        p.rect_filled(
            rect,
            CornerRadius::same(7),
            if hovered { BG_ELEVATED } else { BG_SUBBAR },
        );
        p.rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0, if hovered { ACCENT_BRAND } else { BORDER_SUBTLE }),
            StrokeKind::Inside,
        );

        let mut x = rect.center().x - inner_w * 0.5;
        let last_idx = galleys.len().saturating_sub(1);
        for (idx, g) in galleys.into_iter().enumerate() {
            let kw = (g.size().x + 14.0).max(28.0);
            let krect = Rect::from_min_size(Pos2::new(x, rect.center().y - 10.0), Vec2::new(kw, 20.0));
            p.rect_filled(krect, CornerRadius::same(4), BG_KEYCAP);
            p.rect_stroke(
                krect,
                CornerRadius::same(4),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 30)),
                StrokeKind::Inside,
            );
            p.galley(
                Pos2::new(
                    krect.center().x - g.size().x * 0.5,
                    krect.center().y - g.size().y * 0.5,
                ),
                g,
                TEXT_PRIMARY,
            );
            x += kw;
            if idx < last_idx {
                p.text(
                    Pos2::new(x + plus_w * 0.5, rect.center().y),
                    Align2::CENTER_CENTER,
                    "+",
                    plus_font.clone(),
                    TEXT_MUTED,
                );
                x += plus_w;
            }
        }
    }

    if resp.on_hover_text("Нажмите, чтобы переназначить клавишу").clicked() {
        on_start();
    }
}

/// Narrow 48px left rail icon button with crisp `#FF4D2E` left indicator and hover tooltip.
pub fn rail_nav_button(
    ui: &mut egui::Ui,
    current: &mut NavTab,
    tab: NavTab,
    tooltip: &str,
) {
    let selected = *current == tab;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(36.0, 36.0), Sense::click());

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            Color32::from_rgb(28, 30, 39)
        } else if resp.hovered() {
            Color32::from_rgb(22, 24, 31)
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(8), bg);
        }
        if selected {
            let bar = Rect::from_min_max(
                Pos2::new(rect.left() - 6.0, rect.top() + 7.0),
                Pos2::new(rect.left() - 3.0, rect.bottom() - 7.0),
            );
            p.rect_filled(bar, CornerRadius::same(2), ACCENT_BRAND);
        }
        let col = if selected {
            ACCENT_BRAND
        } else if resp.hovered() {
            TEXT_PRIMARY
        } else {
            TEXT_MUTED
        };
        draw_nav_icon(p, rect.shrink(9.0), tab, col);
    }

    if resp.on_hover_text(tooltip).clicked() {
        *current = tab;
    }
    ui.add_space(6.0);
}

pub fn draw_nav_icon(painter: &egui::Painter, rect: Rect, tab: NavTab, color: Color32) {
    let c = rect.center();
    let s = Stroke::new(1.6, color);
    match tab {
        NavTab::Clips => {
            // Film clapperboard / clips icon (matches Medal's Library icon aesthetic)
            let body = Rect::from_min_max(
                Pos2::new(c.x - 7.0, c.y - 3.0),
                Pos2::new(c.x + 7.0, c.y + 6.5),
            );
            painter.rect_stroke(body, CornerRadius::same(2), s, StrokeKind::Middle);
            // Clapper top bar
            let top = Rect::from_min_max(
                Pos2::new(c.x - 7.0, c.y - 6.8),
                Pos2::new(c.x + 7.0, c.y - 3.0),
            );
            painter.rect_stroke(top, CornerRadius::same(1), s, StrokeKind::Middle);
            // Diagonal clapper stripes
            painter.line_segment([Pos2::new(c.x - 3.2, c.y - 6.8), Pos2::new(c.x - 1.2, c.y - 3.0)], s);
            painter.line_segment([Pos2::new(c.x + 1.8, c.y - 6.8), Pos2::new(c.x + 3.8, c.y - 3.0)], s);
            // Subtle play triangle inside
            let tri = vec![
                Pos2::new(c.x - 2.0, c.y - 0.5),
                Pos2::new(c.x + 3.0, c.y + 2.0),
                Pos2::new(c.x - 2.0, c.y + 4.5),
            ];
            painter.add(Shape::convex_polygon(tri, color, Stroke::NONE));
        }
        NavTab::Video => {
            let body = Rect::from_min_max(
                Pos2::new(c.x - 7.2, c.y - 4.5),
                Pos2::new(c.x + 2.5, c.y + 4.5),
            );
            painter.rect_stroke(body, CornerRadius::same(2), s, StrokeKind::Middle);
            let lens = vec![
                Pos2::new(c.x + 2.5, c.y - 1.6),
                Pos2::new(c.x + 7.2, c.y - 4.0),
                Pos2::new(c.x + 7.2, c.y + 4.0),
                Pos2::new(c.x + 2.5, c.y + 1.6),
            ];
            painter.add(Shape::line(lens, s));
        }
        NavTab::Audio => {
            let cap = Rect::from_min_max(
                Pos2::new(c.x - 3.0, c.y - 7.0),
                Pos2::new(c.x + 3.0, c.y + 1.0),
            );
            painter.rect_stroke(cap, CornerRadius::same(3), s, StrokeKind::Middle);
            let arc: Vec<Pos2> = (0..=8)
                .map(|i| {
                    let ang = (i as f32 / 8.0) * std::f32::consts::PI;
                    Pos2::new(c.x + 5.2 * ang.cos(), c.y - 0.5 + 4.6 * ang.sin())
                })
                .collect();
            painter.add(Shape::line(arc, s));
            painter.line_segment([Pos2::new(c.x, c.y + 4.1), Pos2::new(c.x, c.y + 7.0)], s);
            painter.line_segment([Pos2::new(c.x - 3.2, c.y + 7.0), Pos2::new(c.x + 3.2, c.y + 7.0)], s);
        }
        NavTab::Settings => {
            // Clean 3-slider settings icon
            for (dy, knob_x) in [(-4.8f32, c.x - 2.6), (0.0, c.x + 2.8), (4.8, c.x - 1.2)] {
                painter.line_segment(
                    [Pos2::new(c.x - 7.0, c.y + dy), Pos2::new(c.x + 7.0, c.y + dy)],
                    Stroke::new(1.4, color),
                );
                painter.circle_filled(Pos2::new(knob_x, c.y + dy), 2.2, color);
            }
        }
    }
}

/// Draws a sleek 24-segment VU-meter with vertical Noise Gate threshold tick.
pub fn draw_vu_meter(ui: &mut egui::Ui, level: f32, noise_gate: f32, width: f32, height: f32) {
    let level = level.clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, CornerRadius::same(4), BG_BASE);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    let segments = 24;
    let gap = 2.0;
    let inner = rect.shrink(2.0);
    let seg_w = (inner.width() - gap * (segments - 1) as f32) / segments as f32;
    let gated_out = noise_gate > 0.0001 && level < noise_gate;

    for i in 0..segments {
        let frac = (i as f32 + 0.5) / segments as f32;
        if frac <= level {
            let color = if gated_out {
                Color32::from_rgb(76, 84, 102)
            } else if frac < 0.65 {
                ACCENT_GREEN
            } else if frac < 0.85 {
                ACCENT_AMBER
            } else {
                ACCENT_BRAND
            };
            let x0 = inner.left() + i as f32 * (seg_w + gap);
            let seg_rect =
                Rect::from_min_size(Pos2::new(x0, inner.top()), Vec2::new(seg_w, inner.height()));
            painter.rect_filled(seg_rect, CornerRadius::same(2), color);
        }
    }

    if noise_gate > 0.0001 {
        let gx = inner.left() + inner.width() * noise_gate.clamp(0.0, 1.0);
        painter.line_segment(
            [Pos2::new(gx, rect.top()), Pos2::new(gx, rect.bottom())],
            Stroke::new(2.0, Color32::from_rgb(250, 204, 21)),
        );
    }
}

/// Draws a small crisp folder vector icon.
pub fn draw_folder_icon(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.4, color);
    let body = Rect::from_min_max(Pos2::new(c.x - 6.0, c.y - 2.6), Pos2::new(c.x + 6.0, c.y + 4.8));
    painter.rect_stroke(body, CornerRadius::same(1), s, StrokeKind::Middle);
    painter.line_segment([Pos2::new(c.x - 6.0, c.y - 2.6), Pos2::new(c.x - 4.5, c.y - 4.8)], s);
    painter.line_segment([Pos2::new(c.x - 4.5, c.y - 4.8), Pos2::new(c.x - 0.8, c.y - 4.8)], s);
    painter.line_segment([Pos2::new(c.x - 0.8, c.y - 4.8), Pos2::new(c.x + 0.8, c.y - 2.6)], s);
}

/// Draws a small crisp magnifying glass icon.
pub fn draw_search_icon(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.4, color);
    painter.circle_stroke(Pos2::new(c.x - 1.5, c.y - 1.5), 4.0, s);
    painter.line_segment([Pos2::new(c.x + 1.5, c.y + 1.5), Pos2::new(c.x + 5.0, c.y + 5.0)], s);
}

/// Compact icon-only button for card footers (Copy / Folder / Trash).
#[derive(Clone, Copy)]
pub enum MiniIcon {
    Copy { copied: bool },
    Folder,
    Trash,
    Refresh,
    Pause,
    Play,
    Mic { muted: bool },
    Volume { muted: bool, has_audio: bool },
    Close,
    Back,
    Gear,
    External,
    Scissors { active: bool },
    Compress,
    Camera,
    Edit,
}

pub fn mini_icon_button(ui: &mut egui::Ui, icon: MiniIcon, tooltip: &str) -> egui::Response {
    let size = Vec2::new(26.0, 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let (fill, border, fg) = match icon {
            MiniIcon::Copy { copied: true } => (
                Color32::from_rgba_unmultiplied(34, 197, 94, 34),
                Color32::from_rgba_unmultiplied(34, 197, 94, 150),
                Color32::from_rgb(134, 239, 172),
            ),
            MiniIcon::Trash if hovered => (
                Color32::from_rgba_unmultiplied(239, 68, 68, 38),
                ACCENT_RED,
                Color32::from_rgb(252, 165, 165),
            ),
            MiniIcon::Mic { muted: true } => (
                Color32::from_rgba_unmultiplied(239, 68, 68, 32),
                Color32::from_rgba_unmultiplied(239, 68, 68, 120),
                Color32::from_rgb(248, 113, 113),
            ),
            MiniIcon::Volume { has_audio: false, .. } => (
                Color32::TRANSPARENT,
                Color32::TRANSPARENT,
                Color32::from_rgb(86, 92, 106),
            ),
            MiniIcon::Volume { muted: true, has_audio: true } => (
                Color32::from_rgba_unmultiplied(239, 68, 68, 28),
                Color32::from_rgba_unmultiplied(239, 68, 68, 110),
                Color32::from_rgb(248, 113, 113),
            ),
            MiniIcon::Scissors { active: true } => (
                ACCENT_BRAND_SOFT,
                ACCENT_BRAND,
                ACCENT_BRAND,
            ),
            _ if hovered => (BG_ELEVATED, BORDER_HOVER, TEXT_PRIMARY),
            _ => (Color32::TRANSPARENT, Color32::TRANSPARENT, TEXT_MUTED),
        };
        let p = ui.painter();
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(6), fill);
        }
        if border != Color32::TRANSPARENT {
            p.rect_stroke(rect, CornerRadius::same(6), Stroke::new(1.0, border), StrokeKind::Inside);
        }
        draw_mini_icon(p, rect.center(), icon, fg);
    }
    resp.on_hover_text(tooltip)
}

pub fn draw_mini_icon(p: &egui::Painter, c: Pos2, icon: MiniIcon, color: Color32) {
    let st = Stroke::new(1.4, color);
    match icon {
        MiniIcon::Copy { copied: true } => {
            p.line_segment([Pos2::new(c.x - 4.2, c.y), Pos2::new(c.x - 1.0, c.y + 3.2)], st);
            p.line_segment([Pos2::new(c.x - 1.0, c.y + 3.2), Pos2::new(c.x + 4.8, c.y - 3.6)], st);
        }
        MiniIcon::Copy { copied: false } => {
            let b = Rect::from_center_size(Pos2::new(c.x, c.y + 1.0), Vec2::new(8.4, 9.6));
            p.rect_stroke(b, CornerRadius::same(1), st, StrokeKind::Inside);
            let t = Rect::from_center_size(Pos2::new(c.x, c.y - 4.0), Vec2::new(4.4, 2.4));
            p.rect_filled(t, CornerRadius::same(1), color);
        }
        MiniIcon::Folder => draw_folder_icon(p, c, color),
        MiniIcon::Trash => {
            p.line_segment([Pos2::new(c.x - 5.0, c.y - 3.5), Pos2::new(c.x + 5.0, c.y - 3.5)], st);
            p.line_segment([Pos2::new(c.x - 2.0, c.y - 5.4), Pos2::new(c.x + 2.0, c.y - 5.4)], st);
            let body = Rect::from_min_max(Pos2::new(c.x - 3.8, c.y - 3.0), Pos2::new(c.x + 3.8, c.y + 5.2));
            p.rect_stroke(body, CornerRadius::same(1), st, StrokeKind::Inside);
            p.line_segment([Pos2::new(c.x - 1.2, c.y - 1.0), Pos2::new(c.x - 1.2, c.y + 3.4)], st);
            p.line_segment([Pos2::new(c.x + 1.2, c.y - 1.0), Pos2::new(c.x + 1.2, c.y + 3.4)], st);
        }
        MiniIcon::Refresh => {
            // Crisp circular refresh arc + arrowhead
            let r = 4.6;
            let pts: Vec<Pos2> = (0..=14)
                .map(|i| {
                    let ang = -0.6 + (i as f32 / 14.0) * 4.9;
                    Pos2::new(c.x + r * ang.cos(), c.y + r * ang.sin())
                })
                .collect();
            p.add(Shape::line(pts, st));
            let tip = Pos2::new(c.x + r * (-0.6f32).cos(), c.y + r * (-0.6f32).sin());
            p.line_segment([tip, Pos2::new(tip.x - 3.2, tip.y - 0.5)], st);
            p.line_segment([tip, Pos2::new(tip.x + 0.4, tip.y - 3.2)], st);
        }
        MiniIcon::Volume { muted, has_audio } => {
            // Speaker trapezoid + sound waves or cross
            let cone = vec![
                Pos2::new(c.x - 5.5, c.y - 2.0),
                Pos2::new(c.x - 2.8, c.y - 2.0),
                Pos2::new(c.x + 0.5, c.y - 4.8),
                Pos2::new(c.x + 0.5, c.y + 4.8),
                Pos2::new(c.x - 2.8, c.y + 2.0),
                Pos2::new(c.x - 5.5, c.y + 2.0),
            ];
            p.add(Shape::convex_polygon(cone, color, Stroke::NONE));
            if !has_audio || muted {
                let x_col = if !has_audio { color } else { ACCENT_RED };
                let xs = Stroke::new(1.4, x_col);
                p.line_segment([Pos2::new(c.x + 2.5, c.y - 2.4), Pos2::new(c.x + 6.2, c.y + 2.4)], xs);
                p.line_segment([Pos2::new(c.x + 6.2, c.y - 2.4), Pos2::new(c.x + 2.5, c.y + 2.4)], xs);
            } else {
                let w1: Vec<Pos2> = (0..=6)
                    .map(|i| {
                        let ang = -0.75 + (i as f32 / 6.0) * 1.5;
                        Pos2::new(c.x + 1.4 + 2.8 * ang.cos(), c.y + 2.8 * ang.sin())
                    })
                    .collect();
                let w2: Vec<Pos2> = (0..=6)
                    .map(|i| {
                        let ang = -0.75 + (i as f32 / 6.0) * 1.5;
                        Pos2::new(c.x + 1.4 + 5.2 * ang.cos(), c.y + 5.2 * ang.sin())
                    })
                    .collect();
                p.add(Shape::line(w1, st));
                p.add(Shape::line(w2, st));
            }
        }
        MiniIcon::Close => {
            p.line_segment([Pos2::new(c.x - 3.6, c.y - 3.6), Pos2::new(c.x + 3.6, c.y + 3.6)], st);
            p.line_segment([Pos2::new(c.x + 3.6, c.y - 3.6), Pos2::new(c.x - 3.6, c.y + 3.6)], st);
        }
        MiniIcon::Back => {
            p.line_segment([Pos2::new(c.x + 4.5, c.y), Pos2::new(c.x - 4.0, c.y)], st);
            p.line_segment([Pos2::new(c.x - 4.0, c.y), Pos2::new(c.x - 0.5, c.y - 3.5)], st);
            p.line_segment([Pos2::new(c.x - 4.0, c.y), Pos2::new(c.x - 0.5, c.y + 3.5)], st);
        }
        MiniIcon::Pause => {
            p.rect_filled(Rect::from_center_size(Pos2::new(c.x - 2.4, c.y), Vec2::new(2.4, 9.0)), CornerRadius::same(1), color);
            p.rect_filled(Rect::from_center_size(Pos2::new(c.x + 2.4, c.y), Vec2::new(2.4, 9.0)), CornerRadius::same(1), color);
        }
        MiniIcon::Play => {
            let tri = vec![
                Pos2::new(c.x - 3.0, c.y - 4.6),
                Pos2::new(c.x + 4.6, c.y),
                Pos2::new(c.x - 3.0, c.y + 4.6),
            ];
            p.add(Shape::convex_polygon(tri, color, Stroke::NONE));
        }
        MiniIcon::Mic { muted } => {
            let cap = Rect::from_min_max(Pos2::new(c.x - 2.2, c.y - 5.4), Pos2::new(c.x + 2.2, c.y + 0.6));
            p.rect_stroke(cap, CornerRadius::same(2), st, StrokeKind::Middle);
            p.line_segment([Pos2::new(c.x, c.y + 2.6), Pos2::new(c.x, c.y + 5.2)], st);
            p.line_segment([Pos2::new(c.x - 2.6, c.y + 5.2), Pos2::new(c.x + 2.6, c.y + 5.2)], st);
            if muted {
                p.line_segment(
                    [Pos2::new(c.x - 5.5, c.y - 5.0), Pos2::new(c.x + 5.5, c.y + 5.0)],
                    Stroke::new(1.6, ACCENT_RED),
                );
            }
        }
        MiniIcon::Gear => {
            p.circle_stroke(c, 3.8, st);
            p.circle_filled(c, 1.3, color);
            for i in 0..6 {
                let ang = (i as f32) * std::f32::consts::PI / 3.0;
                p.line_segment(
                    [
                        Pos2::new(c.x + 3.8 * ang.cos(), c.y + 3.8 * ang.sin()),
                        Pos2::new(c.x + 5.6 * ang.cos(), c.y + 5.6 * ang.sin()),
                    ],
                    st,
                );
            }
        }
        MiniIcon::External => {
            let b = Rect::from_min_max(Pos2::new(c.x - 5.0, c.y - 2.5), Pos2::new(c.x + 2.5, c.y + 5.0));
            p.rect_stroke(b, CornerRadius::same(1), st, StrokeKind::Inside);
            p.line_segment([Pos2::new(c.x - 0.5, c.y + 0.5), Pos2::new(c.x + 5.0, c.y - 5.0)], st);
            p.line_segment([Pos2::new(c.x + 1.5, c.y - 5.0), Pos2::new(c.x + 5.0, c.y - 5.0)], st);
            p.line_segment([Pos2::new(c.x + 5.0, c.y - 5.0), Pos2::new(c.x + 5.0, c.y - 1.5)], st);
        }
        MiniIcon::Scissors { .. } => {
            // Crisp scissors: two finger rings on the left + crossed blades pointing right
            p.circle_stroke(Pos2::new(c.x - 3.6, c.y - 3.2), 2.1, st);
            p.circle_stroke(Pos2::new(c.x - 3.6, c.y + 3.2), 2.1, st);
            p.line_segment([Pos2::new(c.x - 1.7, c.y - 2.1), Pos2::new(c.x + 5.4, c.y + 3.4)], st);
            p.line_segment([Pos2::new(c.x - 1.7, c.y + 2.1), Pos2::new(c.x + 5.4, c.y - 3.4)], st);
        }
        MiniIcon::Compress => {
            // Two inward-pointing compression arrows toward a central vertical seam
            p.line_segment([Pos2::new(c.x, c.y - 5.2), Pos2::new(c.x, c.y + 5.2)], st);
            // Left arrow pointing right
            p.line_segment([Pos2::new(c.x - 5.8, c.y), Pos2::new(c.x - 2.0, c.y)], st);
            p.line_segment([Pos2::new(c.x - 2.0, c.y), Pos2::new(c.x - 3.9, c.y - 2.3)], st);
            p.line_segment([Pos2::new(c.x - 2.0, c.y), Pos2::new(c.x - 3.9, c.y + 2.3)], st);
            // Right arrow pointing left
            p.line_segment([Pos2::new(c.x + 5.8, c.y), Pos2::new(c.x + 2.0, c.y)], st);
            p.line_segment([Pos2::new(c.x + 2.0, c.y), Pos2::new(c.x + 3.9, c.y - 2.3)], st);
            p.line_segment([Pos2::new(c.x + 2.0, c.y), Pos2::new(c.x + 3.9, c.y + 2.3)], st);
        }
        MiniIcon::Camera => {
            // Crisp minimalist camera outline for "Сохранить кадр (PNG)"
            let body = Rect::from_min_max(
                Pos2::new(c.x - 6.0, c.y - 2.6),
                Pos2::new(c.x + 6.0, c.y + 4.8),
            );
            p.rect_stroke(body, CornerRadius::same(2), st, StrokeKind::Middle);
            // Top viewfinder hump
            p.line_segment([Pos2::new(c.x - 2.6, c.y - 2.6), Pos2::new(c.x - 1.6, c.y - 4.8)], st);
            p.line_segment([Pos2::new(c.x - 1.6, c.y - 4.8), Pos2::new(c.x + 1.6, c.y - 4.8)], st);
            p.line_segment([Pos2::new(c.x + 1.6, c.y - 4.8), Pos2::new(c.x + 2.6, c.y - 2.6)], st);
            // Lens circle
            p.circle_stroke(Pos2::new(c.x, c.y + 1.1), 2.3, st);
        }
        MiniIcon::Edit => {
            // Crisp diagonal pencil glyph for Rename & Note
            p.line_segment(
                [Pos2::new(c.x - 4.4, c.y + 4.4), Pos2::new(c.x + 3.2, c.y - 3.2)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x - 2.0, c.y + 4.8), Pos2::new(c.x + 5.0, c.y - 2.2)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x + 3.2, c.y - 3.2), Pos2::new(c.x + 5.0, c.y - 2.2)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x - 4.4, c.y + 4.4), Pos2::new(c.x - 5.2, c.y + 5.2)],
                st,
            );
            p.line_segment(
                [Pos2::new(c.x - 5.2, c.y + 5.2), Pos2::new(c.x - 2.0, c.y + 4.8)],
                st,
            );
        }
    }
}

/// Deterministic game accent color for badges and sidebar game dots.
pub fn game_accent_color(game: &str) -> Color32 {
    let lower = game.to_ascii_lowercase();
    if lower == "desktop" || lower == "clip" {
        return TEXT_SECONDARY;
    }
    let hash: usize = lower
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    match hash % 5 {
        0 => Color32::from_rgb(255, 107, 74),  // warm coral
        1 => Color32::from_rgb(52, 211, 153),  // emerald
        2 => Color32::from_rgb(96, 165, 250),  // sky
        3 => Color32::from_rgb(192, 132, 252), // violet
        _ => Color32::from_rgb(251, 191, 36),  // amber
    }
}

pub fn draw_game_pill(ui: &mut egui::Ui, game: &str) {
    let col = game_accent_color(game);
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 30))
        .stroke(Stroke::new(
            1.0,
            Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 110),
        ))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(game)
                    .family(semibold_family())
                    .size(10.5)
                    .color(col),
            );
        });
}

/// Renders the clean 3-card empty state inspired by Medal's Library onboarding
/// (Launch game -> Press hotkey -> Browse & share), using crisp vector illustrations.
pub fn render_empty_library_steps(
    ui: &mut egui::Ui,
    hotkey: &str,
    buffer_secs: u32,
) {
    let avail = ui.available_size();
    let max_w = avail.x.min(820.0);
    let top_pad = ((avail.y - 310.0) * 0.36).max(24.0);
    ui.add_space(top_pad);

    ui.vertical_centered(|ui| {
        ui.set_max_width(max_w);
        ui.columns(3, |cols| {
            // Card 1: Launch a game
            empty_step_card(
                &mut cols[0],
                "Запусти игру",
                "rust-replay автоматически подхватит игру и будет держать буфер в RAM.",
                None,
                draw_step1_gamepad,
            );

            // Card 2: Press hotkey
            let dur_txt = format_duration_short(buffer_secs);
            empty_step_card(
                &mut cols[1],
                "Нажми",
                &format!("Мгновенно сохранит последние {dur_txt} геймплея без просадок FPS."),
                Some(hotkey),
                draw_step2_monitor_replay,
            );

            // Card 3: Browse & share
            empty_step_card(
                &mut cols[2],
                "Смотри и делись",
                "Открывай предпросмотр прямо здесь и копируй клипы в Discord по Ctrl+V.",
                None,
                draw_step3_clip_grid,
            );
        });
    });
}

fn empty_step_card(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    hotkey_inline: Option<&str>,
    draw_art: impl FnOnce(&egui::Painter, Rect),
) {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let art_w = ui.available_width();
            let (art_rect, _) = ui.allocate_exact_size(Vec2::new(art_w, 128.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(art_rect, CornerRadius::same(7), BG_SUBBAR);
            p.rect_stroke(
                art_rect,
                CornerRadius::same(7),
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            draw_art(p, art_rect);

            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(
                    RichText::new(title)
                        .family(semibold_family())
                        .size(13.5)
                        .color(TEXT_PRIMARY),
                );
                if let Some(hk) = hotkey_inline {
                    for key in hk.split('+').map(str::trim).filter(|s| !s.is_empty()) {
                        Frame::new()
                            .fill(BG_KEYCAP)
                            .stroke(Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(255, 255, 255, 32),
                            ))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(5, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(key.to_ascii_uppercase())
                                        .family(semibold_family())
                                        .size(10.5)
                                        .color(TEXT_PRIMARY),
                                );
                            });
                    }
                }
            });
            ui.add_space(4.0);
            ui.label(RichText::new(description).size(11.5).color(TEXT_SECONDARY));
            ui.add_space(4.0);
        });
}

fn draw_step1_gamepad(p: &egui::Painter, rect: Rect) {
    let c = rect.center();
    let box_rect = Rect::from_center_size(c, Vec2::splat(78.0));
    p.rect_stroke(
        box_rect,
        CornerRadius::same(12),
        Stroke::new(1.3, Color32::from_rgba_unmultiplied(255, 255, 255, 90)),
        StrokeKind::Inside,
    );
    let st = Stroke::new(1.5, Color32::from_rgb(220, 224, 232));
    // Gamepad outline (clean minimalist silhouette)
    let pts = vec![
        Pos2::new(c.x - 16.0, c.y - 12.0),
        Pos2::new(c.x + 16.0, c.y - 12.0),
        Pos2::new(c.x + 23.0, c.y + 10.0),
        Pos2::new(c.x + 15.0, c.y + 14.0),
        Pos2::new(c.x + 8.0, c.y + 5.0),
        Pos2::new(c.x - 8.0, c.y + 5.0),
        Pos2::new(c.x - 15.0, c.y + 14.0),
        Pos2::new(c.x - 23.0, c.y + 10.0),
        Pos2::new(c.x - 16.0, c.y - 12.0),
    ];
    p.add(Shape::line(pts, st));
    // D-pad
    p.line_segment([Pos2::new(c.x - 13.0, c.y - 3.0), Pos2::new(c.x - 7.0, c.y - 3.0)], st);
    p.line_segment([Pos2::new(c.x - 10.0, c.y - 6.0), Pos2::new(c.x - 10.0, c.y)], st);
    // Face buttons
    let btn_col = ACCENT_BRAND;
    p.circle_filled(Pos2::new(c.x + 10.0, c.y - 6.0), 1.7, btn_col);
    p.circle_filled(Pos2::new(c.x + 13.5, c.y - 2.5), 1.7, Color32::from_rgb(220, 224, 232));
    p.circle_filled(Pos2::new(c.x + 6.5, c.y - 2.5), 1.7, Color32::from_rgb(220, 224, 232));
    p.circle_filled(Pos2::new(c.x + 10.0, c.y + 1.0), 1.7, Color32::from_rgb(220, 224, 232));
}

fn draw_step2_monitor_replay(p: &egui::Painter, rect: Rect) {
    let c = rect.center();
    let monitor = Rect::from_center_size(Pos2::new(c.x, c.y - 6.0), Vec2::new(118.0, 74.0));
    let st = Stroke::new(1.4, Color32::from_rgb(210, 214, 224));
    p.rect_filled(monitor, CornerRadius::same(4), BG_BASE);
    p.rect_stroke(monitor, CornerRadius::same(4), st, StrokeKind::Inside);
    // Corner viewfinder ticks
    let inner = monitor.shrink(7.0);
    let tick = Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 160));
    for (sx, sy) in [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
        let corner = Pos2::new(
            if sx < 0.0 { inner.left() } else { inner.right() },
            if sy < 0.0 { inner.top() } else { inner.bottom() },
        );
        p.line_segment([corner, Pos2::new(corner.x - sx * 7.0, corner.y)], tick);
        p.line_segment([corner, Pos2::new(corner.x, corner.y - sy * 7.0)], tick);
    }
    // Stand
    p.line_segment([Pos2::new(c.x - 10.0, monitor.bottom()), Pos2::new(c.x - 14.0, monitor.bottom() + 12.0)], st);
    p.line_segment([Pos2::new(c.x + 10.0, monitor.bottom()), Pos2::new(c.x + 14.0, monitor.bottom() + 12.0)], st);
    p.line_segment([Pos2::new(c.x - 24.0, monitor.bottom() + 12.0), Pos2::new(c.x + 24.0, monitor.bottom() + 12.0)], st);

    // Circular replay arrow in brand accent
    let ac = monitor.center();
    let r = 13.0;
    let arc_stroke = Stroke::new(3.0, ACCENT_BRAND);
    let pts: Vec<Pos2> = (0..=18)
        .map(|i| {
            let ang = -1.9 + (i as f32 / 18.0) * 4.9;
            Pos2::new(ac.x + r * ang.cos(), ac.y + r * ang.sin())
        })
        .collect();
    p.add(Shape::line(pts, arc_stroke));
    let tip = Pos2::new(ac.x + r * (-1.9f32).cos(), ac.y + r * (-1.9f32).sin());
    let head = vec![
        tip,
        Pos2::new(tip.x + 8.0, tip.y - 2.0),
        Pos2::new(tip.x + 2.5, tip.y + 7.5),
    ];
    p.add(Shape::convex_polygon(head, ACCENT_BRAND, Stroke::NONE));
}

fn draw_step3_clip_grid(p: &egui::Painter, rect: Rect) {
    let grid_rect = Rect::from_center_size(rect.center(), Vec2::new(142.0, 88.0));
    let gap = 5.0;
    let cell_w = (grid_rect.width() - gap * 2.0) / 3.0;
    let cell_h = (grid_rect.height() - gap * 2.0) / 3.0;
    for row in 0..3 {
        for col in 0..3 {
            let x = grid_rect.left() + col as f32 * (cell_w + gap);
            let y = grid_rect.top() + row as f32 * (cell_h + gap);
            let cell = Rect::from_min_size(Pos2::new(x, y), Vec2::new(cell_w, cell_h));
            let highlight = row == 1 && col == 1;
            p.rect_filled(
                cell,
                CornerRadius::same(3),
                if highlight { ACCENT_BRAND_SOFT } else { BG_CARD },
            );
            p.rect_stroke(
                cell,
                CornerRadius::same(3),
                Stroke::new(
                    1.0,
                    if highlight {
                        ACCENT_BRAND
                    } else {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 45)
                    },
                ),
                StrokeKind::Inside,
            );
            let cc = cell.center();
            let tri = vec![
                Pos2::new(cc.x - 2.6, cc.y - 3.6),
                Pos2::new(cc.x + 3.6, cc.y),
                Pos2::new(cc.x - 2.6, cc.y + 3.6),
            ];
            p.add(Shape::convex_polygon(
                tri,
                if highlight { ACCENT_BRAND } else { TEXT_MUTED },
                Stroke::NONE,
            ));
        }
    }
}

pub fn format_duration_short(total_secs: u32) -> String {
    if total_secs >= 60 && total_secs.is_multiple_of(60) {
        format!("{} мин", total_secs / 60)
    } else if total_secs >= 60 {
        format!("{} мин {} с", total_secs / 60, total_secs % 60)
    } else {
        format!("{total_secs} с")
    }
}

pub fn format_mm_ss(total_secs: u32) -> String {
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

pub fn format_clip_duration(secs: f64) -> String {
    let total = secs.round().max(0.0) as u32;
    let m = total / 60;
    let s = total % 60;
    format!("{m}:{s:02}")
}

pub fn format_clip_duration_tenths(secs: f64) -> String {
    let clamped = secs.max(0.0);
    let total_tenths = (clamped * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let m = total_secs / 60;
    let s = total_secs % 60;
    format!("{m}:{s:02}.{tenths}")
}

pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} ГБ", b / GB)
    } else if b >= MB {
        format!("{:.1} МБ", b / MB)
    } else if b >= KB {
        format!("{:.0} КБ", b / KB)
    } else {
        format!("{bytes} Б")
    }
}
