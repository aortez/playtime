//! Lightweight Markdown renderer for chat turns (headings, bullet & numbered
//! lists, fenced code blocks, bold, italic, and inline code pills).

use crate::theme::ChatTheme;
use egui::{Color32, CornerRadius, Margin, RichText, Stroke};

/// Render Markdown text cleanly inside a chat card using `theme`.
pub fn render_markdown(ui: &mut egui::Ui, theme: &ChatTheme, text: &str) {
    let mut in_code = false;
    let mut code_buf = String::new();
    let mut para_buf = String::new();

    let flush_para = |ui: &mut egui::Ui, buf: &mut String| {
        if !buf.is_empty() {
            ui.add(
                egui::Label::new(inline_markdown_job(theme, buf, 14.0, theme.ink_primary)).wrap(),
            );
            buf.clear();
        }
    };

    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") {
            flush_para(ui, &mut para_buf);
            if in_code {
                if !code_buf.is_empty() {
                    draw_code_block(ui, theme, &code_buf);
                    code_buf.clear();
                }
                in_code = false;
            } else {
                in_code = true;
            }
            continue;
        }
        if in_code {
            code_buf.push_str(raw_line);
            code_buf.push('\n');
            continue;
        }
        if raw_line.trim().is_empty() {
            flush_para(ui, &mut para_buf);
            ui.add_space(4.0);
            continue;
        }
        if let Some((heading, size)) = parse_heading(trimmed) {
            flush_para(ui, &mut para_buf);
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(inline_markdown_job(theme, heading, size, Color32::WHITE)).wrap(),
            );
            continue;
        }
        if let Some(item) = parse_bullet(trimmed) {
            flush_para(ui, &mut para_buf);
            let indent = (raw_line.len() - trimmed.len()).min(8) as f32 * 4.0 + 8.0;
            let mut job = egui::text::LayoutJob::default();
            job.append(
                "• ",
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(14.0),
                    color: theme.ink_muted,
                    ..Default::default()
                },
            );
            append_inline_markdown(&mut job, theme, item, 14.0, theme.ink_primary);
            ui.indent(("md-bullet", indent as i32), |ui| {
                ui.add(egui::Label::new(job).wrap());
            });
            continue;
        }
        if let Some((prefix, item)) = parse_numbered(trimmed) {
            flush_para(ui, &mut para_buf);
            let indent = (raw_line.len() - trimmed.len()).min(8) as f32 * 4.0 + 8.0;
            let mut job = egui::text::LayoutJob::default();
            job.append(
                prefix,
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(14.0),
                    color: theme.ink_secondary,
                    ..Default::default()
                },
            );
            append_inline_markdown(&mut job, theme, item, 14.0, theme.ink_primary);
            ui.indent(("md-num", indent as i32), |ui| {
                ui.add(egui::Label::new(job).wrap());
            });
            continue;
        }
        if !para_buf.is_empty() {
            para_buf.push('\n');
        }
        para_buf.push_str(raw_line);
    }

    if in_code && !code_buf.is_empty() {
        draw_code_block(ui, theme, &code_buf);
    } else {
        flush_para(ui, &mut para_buf);
    }
}

fn draw_code_block(ui: &mut egui::Ui, theme: &ChatTheme, code: &str) {
    let inner_max_w = (ui.available_width() - 18.0).max(100.0);
    egui::Frame::NONE
        .fill(theme.bg_inset)
        .stroke(Stroke::new(1.0, theme.border_subtle))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_max_width(inner_max_w);
            egui::ScrollArea::horizontal()
                .max_width(inner_max_w)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(code.trim_end())
                            .monospace()
                            .small()
                            .color(theme.sky),
                    );
                });
        });
}

fn parse_heading(trimmed: &str) -> Option<(&str, f32)> {
    if let Some(h) = trimmed.strip_prefix("### ") {
        Some((h.trim(), 14.5))
    } else if let Some(h) = trimmed.strip_prefix("## ") {
        Some((h.trim(), 15.5))
    } else if let Some(h) = trimmed.strip_prefix("# ") {
        Some((h.trim(), 16.5))
    } else {
        None
    }
}

fn parse_bullet(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
}

fn parse_numbered(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 3 {
        return None;
    }
    let rest = &trimmed[digits..];
    rest.strip_prefix(". ")
        .map(|item| (&trimmed[..digits + 2], item))
}

/// Build an inline-styled `LayoutJob` supporting `**bold**`, `*italic*`, and `` `code` ``.
pub fn inline_markdown_job(
    theme: &ChatTheme,
    text: &str,
    size: f32,
    default_color: Color32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    append_inline_markdown(&mut job, theme, text, size, default_color);
    job
}

pub fn append_inline_markdown(
    job: &mut egui::text::LayoutJob,
    theme: &ChatTheme,
    text: &str,
    size: f32,
    default_color: Color32,
) {
    let base_fmt = egui::TextFormat {
        font_id: egui::FontId::proportional(size),
        color: default_color,
        ..Default::default()
    };
    let bold_fmt = egui::TextFormat {
        font_id: egui::FontId::proportional(size + 0.5),
        color: Color32::WHITE,
        ..Default::default()
    };
    let code_fmt = egui::TextFormat {
        font_id: egui::FontId::monospace((size - 1.0).max(11.0)),
        color: theme.sky,
        background: theme.bg_inset,
        ..Default::default()
    };
    let italic_fmt = egui::TextFormat {
        font_id: egui::FontId::proportional(size),
        color: theme.ink_secondary,
        italics: true,
        ..Default::default()
    };

    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;
    let flush_plain = |job: &mut egui::text::LayoutJob, start: usize, end: usize| {
        if start < end {
            job.append(&text[start..end], 0.0, base_fmt.clone());
        }
    };

    while i < bytes.len() {
        if text[i..].starts_with("**")
            && let Some(rel_end) = text[i + 2..].find("**")
            && rel_end > 0
        {
            flush_plain(job, plain_start, i);
            let inner = &text[i + 2..i + 2 + rel_end];
            job.append(inner, 0.0, bold_fmt.clone());
            i += 2 + rel_end + 2;
            plain_start = i;
            continue;
        }
        if bytes[i] == b'`'
            && let Some(rel_end) = text[i + 1..].find('`')
            && rel_end > 0
        {
            flush_plain(job, plain_start, i);
            let inner = &text[i + 1..i + 1 + rel_end];
            job.append(inner, 0.0, code_fmt.clone());
            i += 1 + rel_end + 1;
            plain_start = i;
            continue;
        }
        if bytes[i] == b'*'
            && !text[i..].starts_with("**")
            && let Some(rel_end) = text[i + 1..].find('*')
            && rel_end > 0
        {
            flush_plain(job, plain_start, i);
            let inner = &text[i + 1..i + 1 + rel_end];
            job.append(inner, 0.0, italic_fmt.clone());
            i += 1 + rel_end + 1;
            plain_start = i;
            continue;
        }
        let ch = text[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    flush_plain(job, plain_start, text.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_markdown_splits_bold_code_and_italic_spans() {
        let theme = ChatTheme::default();
        let job = inline_markdown_job(
            &theme,
            "Run `get_vitals` before **Confirm & Run** for *safe* moves.",
            14.0,
            theme.ink_primary,
        );
        assert_eq!(
            job.text,
            "Run get_vitals before Confirm & Run for safe moves."
        );
        assert!(job.sections.len() >= 7);
        assert_eq!(job.sections[1].format.color, theme.sky);
        assert_eq!(job.sections[3].format.color, Color32::WHITE);
        assert!(job.sections[5].format.italics);
    }

    #[test]
    fn block_parsers_recognize_headings_bullets_and_numbered_items() {
        assert_eq!(parse_heading("## Summary"), Some(("Summary", 15.5)));
        assert_eq!(parse_bullet("- First item"), Some("First item"));
        assert_eq!(
            parse_numbered("12. Check clearance"),
            Some(("12. ", "Check clearance"))
        );
        assert_eq!(parse_numbered("1234. Too many digits"), None);
    }
}
