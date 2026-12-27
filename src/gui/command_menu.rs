//! Composer-anchored completion overlay and keyboard routing.
//! Layout uses the previous composer rectangle during interaction and the current rectangle during drawing. Row selection and tooltip geometry share one layout function. A bounded visible range follows the selected row.
//! Arrow keys select an enabled entry. Enter and Tab accept its completion; Escape closes the current query. Acceptance consumes the gesture before the composer processes input. The completed command waits for a later Enter.
//! Pointer selection consumes its press while preserving composer focus. Popup height fits the larger available region above or below the editor. Caption and tooltip drawing use the existing font cache and clip rectangles. This overlay owns CPU strings and selection state supplied by its caller.

use crate::font::{FontId, FontSystem};
use crate::platform::Key;
use crate::render::{DrawList, Rect};

use super::{Frame, Ui};

pub struct Row {
    pub caption: String,
    pub detail: String,
    pub enabled: bool,
}

pub enum Action {
    Accept(usize),
    Dismiss,
}

struct Layout {
    rect: Rect,
    first: usize,
    visible: usize,
    row_height: f32,
    padding: f32,
    tooltip: Rect,
}

fn layout(
    viewport: Rect,
    anchor: Rect,
    scale: f32,
    px: f32,
    count: usize,
    selected: usize,
) -> Option<Layout> {
    if anchor.is_empty() || viewport.is_empty() || count == 0 {
        return None;
    }

    let padding = (8.0 * scale).round().max(4.0);
    let row_height = (px * 1.75).ceil().max((24.0 * scale).round());
    let tooltip_height = (px * 4.5).ceil() + padding * 2.0;
    let above = (anchor.y - viewport.y - padding).max(0.0);
    let below = (viewport.bottom() - anchor.bottom() - padding).max(0.0);
    let room = above.max(below);
    let visible = ((room - tooltip_height - padding * 2.0) / row_height)
        .floor().max(0.0) as usize;
    let visible = visible.min(count);
    if visible == 0 {
        return None;
    }

    let height = visible as f32 * row_height + tooltip_height + padding * 2.0;
    let width = anchor.w.max(320.0 * scale)
        .min((viewport.w - padding * 2.0).max(0.0));
    if width <= padding * 2.0 {
        return None;
    }

    let x = anchor.x.clamp(
        viewport.x + padding,
        (viewport.right() - padding - width).max(viewport.x + padding),
    );
    let y = if above >= below {
        anchor.y - padding - height
    } else {
        anchor.bottom() + padding
    };
    let selected = selected.min(count - 1);
    let first = selected.saturating_add(1).saturating_sub(visible)
        .min(count - visible);
    let rect = Rect::new(x.round(), y.round(), width.round(), height.round());
    let tooltip = Rect::new(
        rect.x + padding,
        rect.y + padding + visible as f32 * row_height,
        rect.w - padding * 2.0,
        tooltip_height,
    );

    Some(Layout { rect, first, visible, row_height, padding, tooltip })
}

fn advance(rows: &[Row], selected: usize, direction: isize) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let mut index = selected.min(rows.len() - 1);
    for _ in 0..rows.len() {
        index = (index as isize + direction).rem_euclid(rows.len() as isize) as usize;
        if rows[index].enabled {
            return index;
        }
    }
    selected.min(rows.len() - 1)
}

impl<'a> Frame<'a> {
    /// Consumes completion gestures before declaring the associated text editor.
    /// widget is the retained composer identity. The caller supplies the current bounded row list and keeps selection across matching queries.
    pub fn command_menu_input(
        &mut self,
        widget: u64,
        rows: &[Row],
        selected: &mut usize,
    ) -> Option<Action> {
        if rows.is_empty() || !self.ui.widget_focused(widget)
            || !self.ui.enabled() || self.ui.popup_owner != 0
        {
            return None;
        }

        self.ui.command_owner = widget;
        *selected = (*selected).min(rows.len() - 1);
        let geometry = layout(
            self.ui.viewport(), self.ui.widget_rect(widget),
            self.ui.scale(), self.ui.text_px(),
            rows.len(), *selected,
        );
        let mut action = None;

        if let Some(geometry) = geometry {
            let hovered = self.ui.input.inside
                && geometry.rect.contains(
                    self.ui.input.mouse.0, self.ui.input.mouse.1,
                );
            if hovered {
                self.ui.cursor = crate::platform::CursorKind::Hand;
                if self.ui.input.wheel != 0.0 {
                    let direction = if self.ui.input.wheel > 0.0 { -1 } else { 1 };
                    *selected = advance(rows, *selected, direction);
                    self.ui.input.consume_wheel();
                }
                if self.ui.input.left_pressed() {
                    let top = geometry.rect.y + geometry.padding;
                    let row = ((self.ui.input.mouse.1 - top) / geometry.row_height)
                        .floor() as isize;
                    if row >= 0 && (row as usize) < geometry.visible {
                        let index = geometry.first + row as usize;
                        *selected = index;
                        if rows[index].enabled {
                            action = Some(Action::Accept(index));
                        }
                    }
                    self.ui.input.consume_left();
                }
            }
        }

        for press in &self.ui.input.keys {
            match press.key {
                Key::Up => *selected = advance(rows, *selected, -1),
                Key::Down => *selected = advance(rows, *selected, 1),
                Key::Escape if !press.repeat => action = Some(Action::Dismiss),
                Key::Enter | Key::Tab if !press.repeat => {
                    if rows[*selected].enabled {
                        action = Some(Action::Accept(*selected));
                    }
                }
                _ => {}
            }
        }

        self.ui.input.keys.retain(|press| {
            !matches!(
                press.key,
                Key::Up | Key::Down | Key::Enter | Key::Tab | Key::Escape,
            )
        });
        if action.is_some() {
            self.ui.command_owner = 0;
        }
        action
    }
}

fn elided(
    fonts: &mut FontSystem,
    list: &mut DrawList,
    x: f32,
    baseline: f32,
    text: &str,
    px: f32,
    width: f32,
    color: crate::render::Color,
) {
    if fonts.measure(text, FontId::Mono, px) <= width {
        fonts.draw_text(list, x, baseline, text, FontId::Mono, px, color);
        return;
    }
    let marker = fonts.measure("...", FontId::Mono, px);
    let cut = fonts.fit(text, FontId::Mono, px, (width - marker).max(0.0));
    let advance = fonts.draw_text(
        list, x, baseline, &text[..cut], FontId::Mono, px, color,
    );
    fonts.draw_text(
        list, x + advance, baseline, "...", FontId::Mono, px, color,
    );
}

fn tooltip(
    fonts: &mut FontSystem,
    list: &mut DrawList,
    rect: Rect,
    text: &str,
    px: f32,
    color: crate::render::Color,
) {
    let metrics = fonts.metrics(FontId::Ui, px);
    let height = metrics.line_height.max(1.0);
    let maximum = (rect.h / height).floor().max(1.0) as usize;
    let mut row = 0usize;

    for line in text.lines() {
        let mut remaining = line;
        while !remaining.is_empty() && row < maximum {
            let mut end = fonts.fit(remaining, FontId::Ui, px, rect.w);
            if end == 0 {
                end = remaining.chars().next().unwrap().len_utf8();
            } else if end < remaining.len() {
                if let Some(space) = remaining[..end].rfind(' ') {
                    if space != 0 {
                        end = space;
                    }
                }
            }

            fonts.draw_text(
                list, rect.x, rect.y + row as f32 * height + metrics.ascent,
                &remaining[..end], FontId::Ui, px, color,
            );
            remaining = remaining[end..].trim_start();
            row += 1;
        }
        if line.is_empty() && row < maximum {
            row += 1;
        }
        if row == maximum {
            break;
        }
    }
}

/// Draws completion above application data and below ordinary GUI popup lists.
pub fn draw(
    ui: &Ui,
    fonts: &mut FontSystem,
    list: &mut DrawList,
    widget: u64,
    rows: &[Row],
    selected: usize,
) {
    if rows.is_empty() || !ui.widget_focused(widget) || ui.popup_owner != 0 {
        return;
    }
    let Some(geometry) = layout(
        ui.viewport(), ui.widget_rect(widget), ui.scale(), ui.text_px(),
        rows.len(), selected,
    ) else {
        return;
    };

    let selected = selected.min(rows.len() - 1);
    list.fill_rect(geometry.rect, ui.theme.surface);
    list.stroke_rect(geometry.rect, ui.line(1.0), ui.theme.accent);
    list.push_clip(geometry.rect);

    for offset in 0..geometry.visible {
        let index = geometry.first + offset;
        let row = &rows[index];
        let rect = Rect::new(
            geometry.rect.x + geometry.padding,
            geometry.rect.y + geometry.padding
                + offset as f32 * geometry.row_height,
            geometry.rect.w - geometry.padding * 2.0,
            geometry.row_height,
        );

        if index == selected {
            list.fill_rect(rect, ui.theme.control_active);
        }
        let color = if row.enabled {
            ui.theme.text
        } else {
            ui.theme.text_disabled
        };
        let baseline = fonts.baseline_centered(
            FontId::Mono, ui.text_px(), rect.y, rect.h,
        );
        elided(
            fonts, list,
            rect.x + geometry.padding * 0.5, baseline,
            &row.caption, ui.text_px(),
            rect.w - geometry.padding, color,
        );
    }

    list.hline(
        geometry.tooltip.x, geometry.tooltip.right(),
        geometry.tooltip.y, ui.line(1.0), ui.theme.border_strong,
    );
    let tip = geometry.tooltip.inset(geometry.padding * 0.5);
    list.push_clip(tip);
    tooltip(
        fonts, list, tip, &rows[selected].detail,
        ui.text_px(), ui.theme.text_dim,
    );
    list.pop_clip();
    list.pop_clip();
}

/// Draws a compact known-terminal tooltip next to a hovered editor byte.
/// The caller supplies current localized details. Position follows the pointer and flips above it when the lower region is occupied by the viewport edge.
pub fn draw_known_tooltip(
    ui: &Ui,
    fonts: &mut FontSystem,
    list: &mut DrawList,
    widget: u64,
    text: &str,
) {
    let Some((x, y)) = ui.widget_pointer(widget) else {
        return;
    };
    let viewport = ui.viewport();
    let padding = ui.m(8.0).max(4.0);
    let width = ui.m(360.0).min((viewport.w - padding * 2.0).max(0.0));
    let height = (ui.text_px() * 5.5).ceil() + padding * 2.0;
    if width <= padding * 2.0 || height > viewport.h - padding * 2.0 {
        return;
    }

    let left = (x + padding).clamp(
        viewport.x + padding,
        (viewport.right() - padding - width).max(viewport.x + padding),
    );
    let top = if y + padding + height <= viewport.bottom() - padding {
        y + padding
    } else {
        (y - padding - height).max(viewport.y + padding)
    };
    let rect = Rect::new(left.round(), top.round(), width, height);
    list.fill_rect(rect, ui.theme.surface);
    list.stroke_rect(rect, ui.line(1.0), ui.theme.border_strong);
    let inner = rect.inset(padding);
    list.push_clip(inner);
    tooltip(fonts, list, inner, text, ui.text_px(), ui.theme.text);
    list.pop_clip();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_layout_fits_the_available_viewport() {
        let viewport = Rect::new(0.0, 0.0, 800.0, 600.0);
        let anchor = Rect::new(300.0, 460.0, 480.0, 120.0);
        let layout = layout(viewport, anchor, 1.0, 12.0, 8, 7).unwrap();

        assert!(layout.rect.y >= viewport.y);
        assert!(layout.rect.bottom() <= anchor.y);
        assert!(layout.rect.right() <= viewport.right());
        assert!(layout.first + layout.visible <= 8);
        assert!(7 >= layout.first && 7 < layout.first + layout.visible);
    }

    #[test]
    fn keyboard_selection_skips_disabled_rows() {
        let rows = vec![
            Row { caption: "one".into(), detail: String::new(), enabled: true },
            Row { caption: "two".into(), detail: String::new(), enabled: false },
            Row { caption: "three".into(), detail: String::new(), enabled: true },
        ];
        assert_eq!(advance(&rows, 0, 1), 2);
        assert_eq!(advance(&rows, 2, 1), 0);
        assert_eq!(advance(&rows, 0, -1), 2);
    }
}