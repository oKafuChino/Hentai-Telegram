use chrono::{Local, TimeZone};
use ht_core::{manga_display_id, source_display_name, TaskStatus};
use ht_db::MangaWithDetails;
use ht_tg_api::channel_post_link;
use regex::Regex;
use rust_xlsxwriter::{Color, Format, FormatAlign, Workbook, Worksheet};
use serde_json::Value;
use std::sync::OnceLock;

fn control_chars_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]").unwrap())
}

fn sanitize_excel(val: &str) -> String {
    let cleaned = control_chars_re().replace_all(val, "");
    let neutralized = if cleaned
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r'))
    {
        format!("'{cleaned}")
    } else {
        cleaned.into_owned()
    };
    let mut u16_acc = 0usize;
    let mut cut_byte = None;
    for (idx, c) in neutralized.char_indices() {
        let w = c.len_utf16();
        if u16_acc + w > 32000 {
            cut_byte = Some(idx);
            break;
        }
        u16_acc += w;
    }
    if let Some(byte_idx) = cut_byte {
        let mut s = neutralized[..byte_idx].to_string();
        s.push('…');
        return s;
    }
    neutralized
}

fn display_width(text: &str) -> f64 {
    let first = text.split('\n').next().unwrap_or("");
    first
        .chars()
        .map(|c| if c as u32 > 0x7F { 2.0 } else { 1.0 })
        .sum()
}

fn format_ts(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "未知".to_string())
}

fn chapter_page_count(pages: Option<&str>) -> u32 {
    pages
        .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        .map(|a| a.len() as u32)
        .unwrap_or(0)
}

fn decode_str_list(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw)
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn setup_headers(ws: &mut Worksheet, headers: &[&str], header_fmt: &Format) -> Vec<f64> {
    let mut widths = Vec::with_capacity(headers.len());
    for (col, h) in headers.iter().enumerate() {
        let _ = ws.write_string_with_format(0, col as u16, *h, header_fmt);
        widths.push(display_width(h));
    }
    let _ = ws.set_row_height(0, 22);
    let _ = ws.set_freeze_panes(1, 0);
    widths
}

pub fn build_library_excel(
    mangas: &[MangaWithDetails],
    channel_id: &str,
) -> Result<Vec<u8>, String> {
    let mut wb = Workbook::new();
    let header_fmt = Format::new()
        .set_bold()
        .set_font_color(Color::White)
        .set_background_color(Color::RGB(0x1F4E78))
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter);
    let cell_fmt = Format::new().set_align(FormatAlign::VerticalCenter);

    let manga_headers = [
        "序号",
        "漫画ID",
        "来源",
        "标题",
        "作者",
        "标签",
        "章节数",
        "已上传章节",
        "总页数",
        "状态",
        "状态码",
        "Telegraph链接",
        "频道消息链接",
        "最新任务ID",
        "任务次数",
        "进度/错误",
        "数据库ID",
        "原始ID",
        "入库时间",
    ];
    let ch_headers = [
        "漫画数据库ID",
        "漫画ID",
        "漫画标题",
        "章节序号",
        "章节ID",
        "章节标题",
        "页数",
        "章节状态",
        "Telegraph链接",
    ];

    let ws_m = wb.add_worksheet();
    let _ = ws_m.set_name("在库漫画");
    let mut m_widths = setup_headers(ws_m, &manga_headers, &header_fmt);

    let mut all_page_counts: Vec<Vec<u32>> = Vec::with_capacity(mangas.len());
    for (idx, m) in mangas.iter().enumerate() {
        let row = (idx + 1) as u32;
        let disp_id = manga_display_id(&m.manga.source, &m.manga.source_id);
        let source_name = source_display_name(&m.manga.source);
        let authors = {
            let l = decode_str_list(&m.manga.authors);
            if l.is_empty() {
                "未知".to_string()
            } else {
                l.join("、")
            }
        };
        let tags = {
            let l = decode_str_list(&m.manga.tags);
            if l.is_empty() {
                "暂无".to_string()
            } else {
                l.join("、")
            }
        };
        let uploaded: Vec<&str> = m
            .chapters
            .iter()
            .filter_map(|c| c.telegraph_url.as_deref())
            .filter(|s| !s.is_empty())
            .collect();
        let ch_counts: Vec<u32> = m
            .chapters
            .iter()
            .map(|c| chapter_page_count(c.pages.as_deref()))
            .collect();
        let total_pages: u32 = ch_counts.iter().copied().sum();
        all_page_counts.push(ch_counts);
        let tg_cell = if let Some(idx_u) = m.manga.index_url.as_deref().filter(|s| !s.trim().is_empty()) {
            idx_u.to_string()
        } else if uploaded.len() == 1 {
            uploaded[0].to_string()
        } else {
            uploaded.join("\n")
        };
        let (status_label, status_code, latest_tid, note) = match m.tasks.first() {
            Some(t) => {
                let raw_note = t
                    .error
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&t.progress);
                (
                    TaskStatus::status_label(&t.status).to_string(),
                    t.status.clone(),
                    t.id.clone(),
                    ht_core::security::redact_secrets(raw_note, &[], false, None),
                )
            }
            None => (
                "无任务记录".to_string(),
                String::new(),
                String::new(),
                String::new(),
            ),
        };
        let ch_link = m
            .tasks
            .iter()
            .find_map(|t| t.channel_message_id)
            .map(|mid| {
                if !channel_id.trim().is_empty() {
                    channel_post_link(channel_id, mid)
                } else {
                    format!("#{mid}")
                }
            })
            .unwrap_or_default();
        let created = format_ts(m.manga.created_at);

        let _ = ws_m.write_number_with_format(row, 0, (idx + 1) as f64, &cell_fmt);
        let texts: Vec<(u16, String, bool)> = vec![
            (1, disp_id, false),
            (2, source_name.to_string(), false),
            (3, m.manga.title.clone(), false),
            (4, authors, false),
            (5, tags, false),
            (9, status_label, false),
            (10, status_code, false),
            (11, tg_cell, true),
            (12, ch_link, true),
            (13, latest_tid, false),
            (15, note, false),
            (17, m.manga.source_id.clone(), false),
            (18, created, false),
        ];
        let _ = ws_m.write_number_with_format(row, 6, m.chapters.len() as f64, &cell_fmt);
        let _ = ws_m.write_number_with_format(row, 7, uploaded.len() as f64, &cell_fmt);
        let _ = ws_m.write_number_with_format(row, 8, total_pages as f64, &cell_fmt);
        let _ = ws_m.write_number_with_format(row, 14, m.tasks.len() as f64, &cell_fmt);
        let _ = ws_m.write_number_with_format(row, 16, m.manga.id as f64, &cell_fmt);
        for (col, val, is_link) in texts {
            let s = sanitize_excel(&val);
            m_widths[col as usize] = m_widths[col as usize].max(display_width(&s));
            if is_link
                && (s.starts_with("http://") || s.starts_with("https://"))
                && !s.contains(['\n', '\r', '\t'])
                && s.len() <= 2000
            {
                if ws_m.write_url_with_text(row, col, s.as_str(), &s).is_err() {
                    let _ = ws_m.write_string_with_format(row, col, &s, &cell_fmt);
                }
            } else {
                let _ = ws_m.write_string_with_format(row, col, &s, &cell_fmt);
            }
        }
    }
    let _ = ws_m.autofilter(0, 0, mangas.len() as u32, (manga_headers.len() - 1) as u16);
    for (col, w) in m_widths.iter().enumerate() {
        let _ = ws_m.set_column_width(col as u16, (w + 3.0).clamp(10.0, 50.0));
    }

    let ws_c = wb.add_worksheet();
    let _ = ws_c.set_name("章节明细");
    let mut c_widths = setup_headers(ws_c, &ch_headers, &header_fmt);
    let mut crow = 1u32;
    for (m_idx, m) in mangas.iter().enumerate() {
        let disp_id = manga_display_id(&m.manga.source, &m.manga.source_id);
        let ch_counts = &all_page_counts[m_idx];
        for (c_idx, ch) in m.chapters.iter().enumerate() {
            let _ = ws_c.write_number_with_format(crow, 0, m.manga.id as f64, &cell_fmt);
            let _ = ws_c.write_number_with_format(crow, 3, ch.ordinal as f64, &cell_fmt);
            let _ = ws_c.write_number_with_format(crow, 6, ch_counts[c_idx] as f64, &cell_fmt);
            let tg = ch.telegraph_url.clone().unwrap_or_default();
            for (col, val, is_link) in [
                (1u16, disp_id.as_str(), false),
                (2, m.manga.title.as_str(), false),
                (4, ch.source_id.as_str(), false),
                (5, ch.title.as_str(), false),
                (7, ch.status.as_str(), false),
                (8, tg.as_str(), true),
            ] {
                let s = sanitize_excel(val);
                c_widths[col as usize] = c_widths[col as usize].max(display_width(&s));
                if is_link
                    && (s.starts_with("http://") || s.starts_with("https://"))
                    && !s.contains(['\n', '\r', '\t'])
                    && s.len() <= 2000
                {
                    if ws_c.write_url_with_text(crow, col, s.as_str(), &s).is_err() {
                        let _ = ws_c.write_string_with_format(crow, col, &s, &cell_fmt);
                    }
                } else {
                    let _ = ws_c.write_string_with_format(crow, col, &s, &cell_fmt);
                }
            }
            crow += 1;
        }
    }
    let _ = ws_c.autofilter(0, 0, crow.saturating_sub(1), (ch_headers.len() - 1) as u16);
    for (col, w) in c_widths.iter().enumerate() {
        let _ = ws_c.set_column_width(col as u16, (w + 3.0).clamp(10.0, 50.0));
    }

    wb.save_to_buffer()
        .map_err(|e| format!("生成 Excel 文件失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_valid_xlsx_bytes() {
        let bytes = build_library_excel(&[], "@chan").unwrap();
        assert!(bytes.starts_with(b"PK"));
    }
}
