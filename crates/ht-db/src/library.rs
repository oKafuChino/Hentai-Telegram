use crate::types::{ImportStats, SearchMangaResult, TERMINAL_STATUSES};
use crate::{db_err, decode_json_value, Db};
use ht_core::security::unix_now;
use ht_core::{encode_manga, manga_display_id, normalize_source_alias, JobError, Manga};
use regex::Regex;
use rusqlite::{params, params_from_iter, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use uuid::Uuid;

fn escape_like(val: &str) -> String {
    val.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn display_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(JM|EX|EH|NH)([0-9]{1,16})$").unwrap())
}

impl Db {
    pub fn export_library(&self) -> Result<Value, JobError> {
        let mangas = self.list_manga_with_details()?;
        let mut exported = Vec::with_capacity(mangas.len());
        for m in mangas {
            let chapters: Vec<Value> = m
                .chapters
                .into_iter()
                .map(|ch| {
                    json!({
                        "source_id": ch.source_id,
                        "ordinal": ch.ordinal,
                        "title": ch.title,
                        "pages": ch.pages.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                        "image_urls": ch.image_urls.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                        "telegraph_url": ch.telegraph_url,
                        "telegraph_urls": ch.telegraph_urls.and_then(|s| serde_json::from_str::<Value>(&s).ok()),
                        "status": ch.status,
                    })
                })
                .collect();
            let tasks: Vec<Value> = m
                .tasks
                .into_iter()
                .map(|t| {
                    json!({
                        "id": t.id,
                        "snapshot": serde_json::from_str::<Value>(&t.snapshot).unwrap_or_else(|_| json!({})),
                        "user_id": t.user_id,
                        "chat_id": t.chat_id,
                        "message_id": t.message_id,
                        "channel_message_id": t.channel_message_id,
                        "status": t.status,
                        "phase": t.phase,
                        "attempts": t.attempts,
                        "next_at": t.next_at,
                        "cancel_requested": i64::from(t.cancel_requested),
                        "error_code": t.error_code,
                        "error": t.error,
                        "progress": t.progress,
                        "created_at": t.created_at,
                        "updated_at": t.updated_at,
                    })
                })
                .collect();
            exported.push(json!({
                "source": m.manga.source,
                "source_id": m.manga.source_id,
                "title": m.manga.title,
                "authors": decode_json_value(Some(m.manga.authors), json!([])),
                "tags": decode_json_value(Some(m.manga.tags), json!([])),
                "cover_url": m.manga.cover_url,
                "index_url": m.manga.index_url,
                "created_at": m.manga.created_at,
                "chapters": chapters,
                "tasks": tasks,
            }));
        }
        Ok(json!({
            "version": 1,
            "exported_at": unix_now(),
            "manga_count": exported.len(),
            "mangas": exported,
        }))
    }

    pub fn import_library(
        &self,
        payload: &Value,
        overwrite: bool,
    ) -> Result<ImportStats, JobError> {
        let obj = payload
            .as_object()
            .ok_or_else(|| JobError::validation("无效的漫画库备份格式"))?;
        let mangas = obj
            .get("mangas")
            .and_then(|v| v.as_array())
            .ok_or_else(|| JobError::validation("无效的漫画库备份格式"))?;
        let version = obj.get("version").and_then(|v| v.as_i64()).unwrap_or(1);
        if version != 1 {
            return Err(JobError::validation(format!("不支持的备份版本: {version}")));
        }

        let now = unix_now();
        let mut stats = ImportStats {
            imported_manga: 0,
            skipped_manga: 0,
            imported_chapters: 0,
            imported_tasks: 0,
        };

        self.with_tx(|db| {
            for entry in mangas {
                let Some(e) = entry.as_object() else { continue };
                let raw_source = e.get("source").and_then(|v| v.as_str()).unwrap_or("").trim();
                let source = match normalize_source_alias(raw_source) {
                    Some(s) => s,
                    None => continue,
                };
                let source_id = e.get("source_id").and_then(|v| v.as_str()).unwrap_or("").trim();
                let title = e.get("title").and_then(|v| v.as_str()).unwrap_or("").trim();
                if source_id.is_empty()
                    || title.is_empty()
                    || source_id.contains('/')
                    || source_id.contains('\\')
                    || source_id.contains('\0')
                {
                    continue;
                }

                let existing: Option<i64> = db
                    .query_row(
                        "SELECT id FROM manga WHERE source=? AND source_id=?",
                        [source, source_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(db_err)?;

                if let Some(mid) = existing {
                    if !overwrite {
                        stats.skipped_manga += 1;
                        continue;
                    }
                    let active: Option<i64> = db
                        .query_row(
                            "SELECT 1 FROM tasks WHERE manga_id=? AND status NOT IN ('COMPLETED','FAILED','CANCELLED') LIMIT 1",
                            [mid],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(db_err)?;
                    if active.is_some() {
                        stats.skipped_manga += 1;
                        continue;
                    }
                    db.execute("DELETE FROM tasks WHERE manga_id=?", [mid]).map_err(db_err)?;
                    db.execute("DELETE FROM chapters WHERE manga_id=?", [mid]).map_err(db_err)?;
                    db.execute("DELETE FROM manga WHERE id=?", [mid]).map_err(db_err)?;
                }

                let authors = e
                    .get("authors")
                    .filter(|v| v.is_array())
                    .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()))
                    .unwrap_or_else(|| "[]".to_string());
                let tags = e
                    .get("tags")
                    .filter(|v| v.is_array())
                    .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "[]".to_string()))
                    .unwrap_or_else(|| "[]".to_string());
                let cover_url = e.get("cover_url").and_then(|v| v.as_str());
                let index_url = e.get("index_url").and_then(|v| v.as_str());
                let created_at = e.get("created_at").and_then(|v| v.as_f64()).unwrap_or(now);

                db.execute(
                    "INSERT INTO manga(source, source_id, title, authors, tags, cover_url, index_url, created_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![source, source_id, title, authors, tags, cover_url, index_url, created_at],
                )
                .map_err(db_err)?;
                let manga_id = db.last_insert_rowid();
                stats.imported_manga += 1;

                if let Some(chs) = e.get("chapters").and_then(|v| v.as_array()) {
                    for ch_val in chs {
                        let Some(ch) = ch_val.as_object() else { continue };
                        let Some(ch_sid) = ch
                            .get("source_id")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| {
                                !s.is_empty()
                                    && !s.contains('/')
                                    && !s.contains('\\')
                                    && !s.contains('\0')
                            })
                        else {
                            continue;
                        };
                        let ordinal = ch.get("ordinal").and_then(|v| v.as_i64()).unwrap_or(1);
                        let ch_title = ch.get("title").and_then(|v| v.as_str()).unwrap_or("");
                        let opt_json_field = |k: &str| -> Option<String> {
                            match ch.get(k) {
                                Some(Value::Array(a)) => serde_json::to_string(a).ok(),
                                Some(Value::String(s)) => {
                                    serde_json::from_str::<Value>(s)
                                        .ok()
                                        .filter(|v| v.is_array())
                                        .map(|_| s.clone())
                                }
                                _ => None,
                            }
                        };
                        let pages_str = opt_json_field("pages");
                        let img_urls_str = opt_json_field("image_urls");
                        let tg_urls_str = opt_json_field("telegraph_urls");
                        let tg_url = ch.get("telegraph_url").and_then(|v| v.as_str());
                        let status = ch.get("status").and_then(|v| v.as_str()).unwrap_or("PENDING");

                        db.execute(
                            "INSERT INTO chapters(manga_id, source_id, ordinal, title, pages, image_urls, telegraph_url, telegraph_urls, status) \
                             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) \
                             ON CONFLICT(manga_id, source_id) DO UPDATE SET \
                             ordinal=excluded.ordinal, title=excluded.title, pages=excluded.pages, \
                             image_urls=excluded.image_urls, telegraph_url=excluded.telegraph_url, \
                             telegraph_urls=excluded.telegraph_urls, status=excluded.status",
                            params![manga_id, ch_sid, ordinal, ch_title, pages_str, img_urls_str, tg_url, tg_urls_str, status],
                        )
                        .map_err(db_err)?;
                        stats.imported_chapters += 1;
                    }
                }

                if let Some(tasks) = e.get("tasks").and_then(|v| v.as_array()) {
                    for t_val in tasks {
                        let Some(t) = t_val.as_object() else { continue };
                        let raw_tid = t.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let tid_exists = if raw_tid.is_empty() {
                            true
                        } else {
                            db.query_row("SELECT 1 FROM tasks WHERE id=?", [raw_tid], |r| r.get::<_, i64>(0))
                                .optional()
                                .map_err(db_err)?
                                .is_some()
                        };
                        let task_id = if tid_exists {
                            Uuid::new_v4().simple().to_string()
                        } else {
                            raw_tid.to_string()
                        };
                        let snap_str = match t.get("snapshot") {
                            Some(Value::Object(m)) => serde_json::to_string(m).unwrap_or_default(),
                            Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
                            _ => encode_manga(&Manga {
                                source: source.to_string(),
                                source_id: source_id.to_string(),
                                title: title.to_string(),
                                authors: vec![],
                                chapters: vec![],
                                cover_url: None,
                                tags: vec![],
                                index_url: None,
                            }),
                        };
                        let raw_status = t.get("status").and_then(|v| v.as_str()).unwrap_or("COMPLETED");
                        let status = if TERMINAL_STATUSES.contains(&raw_status) {
                            raw_status
                        } else {
                            "CANCELLED"
                        };
                        db.execute(
                            "INSERT INTO tasks(id, manga_id, snapshot, user_id, chat_id, message_id, channel_message_id, \
                             status, phase, attempts, next_at, cancel_requested, error_code, error, progress, created_at, updated_at) \
                             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?, ?)",
                            params![
                                task_id,
                                manga_id,
                                snap_str,
                                t.get("user_id").and_then(|v| v.as_i64()).unwrap_or(0),
                                t.get("chat_id").and_then(|v| v.as_i64()).unwrap_or(0),
                                t.get("message_id").and_then(|v| v.as_i64()),
                                t.get("channel_message_id").and_then(|v| v.as_i64()),
                                status,
                                t.get("phase").and_then(|v| v.as_str()).unwrap_or("publish"),
                                t.get("attempts").and_then(|v| v.as_i64()).unwrap_or(0),
                                t.get("next_at").and_then(|v| v.as_f64()).unwrap_or(0.0),
                                t.get("error_code").and_then(|v| v.as_str()),
                                t.get("error").and_then(|v| v.as_str()),
                                t.get("progress").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("created_at").and_then(|v| v.as_f64()).unwrap_or(created_at),
                                t.get("updated_at").and_then(|v| v.as_f64()).unwrap_or(created_at),
                            ],
                        )
                        .map_err(db_err)?;
                        stats.imported_tasks += 1;
                    }
                }
            }
            Ok(stats)
        })
    }

    pub fn search_manga(
        &self,
        query: &str,
        source: &str,
        status: &str,
        sort: &str,
        page: i64,
        page_size: i64,
    ) -> Result<SearchMangaResult, JobError> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 100);

        let cte = "WITH latest_tasks AS ( \
                SELECT t.*, ROW_NUMBER() OVER (PARTITION BY t.manga_id ORDER BY t.created_at DESC, t.rowid DESC) AS rn FROM tasks t \
            ), chapter_stats AS ( \
                SELECT manga_id, COUNT(*) AS chapter_count, \
                       SUM(CASE WHEN telegraph_url IS NOT NULL AND telegraph_url != '' THEN 1 ELSE 0 END) AS uploaded_chapter_count, \
                       MIN(CASE WHEN telegraph_url IS NOT NULL AND telegraph_url != '' THEN telegraph_url END) AS first_telegraph_url \
                FROM chapters GROUP BY manga_id \
            ), channel_msgs AS ( \
                SELECT manga_id, MAX(channel_message_id) AS latest_channel_message_id \
                FROM tasks WHERE channel_message_id IS NOT NULL GROUP BY manga_id \
            )";
        let base_from = "FROM manga m \
            LEFT JOIN latest_tasks lt ON lt.manga_id = m.id AND lt.rn = 1 \
            LEFT JOIN chapter_stats cs ON cs.manga_id = m.id \
            LEFT JOIN channel_msgs cm ON cm.manga_id = m.id";

        let mut conds: Vec<String> = Vec::new();
        let mut vals: Vec<rusqlite::types::Value> = Vec::new();

        let src_trimmed = source.trim().to_ascii_lowercase();
        let clean_src = normalize_source_alias(&src_trimmed).unwrap_or(&src_trimmed);
        if !clean_src.is_empty() && clean_src != "all" {
            conds.push("LOWER(m.source) = ?".to_string());
            vals.push(clean_src.to_string().into());
        }

        let clean_q = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if !clean_q.is_empty() {
            let pat = format!("%{}%", escape_like(&clean_q));
            let mut sub = vec![
                "m.title LIKE ? ESCAPE '\\'".to_string(),
                "m.authors LIKE ? ESCAPE '\\'".to_string(),
                "m.tags LIKE ? ESCAPE '\\'".to_string(),
                "m.source_id LIKE ? ESCAPE '\\'".to_string(),
            ];
            for _ in 0..4 {
                vals.push(pat.clone().into());
            }
            if let Some(caps) = display_prefix_re().captures(&clean_q) {
                let mapped = match caps[1].to_ascii_uppercase().as_str() {
                    "JM" => "jmcomic",
                    "EX" => "exhentai",
                    "EH" => "ehentai",
                    _ => "nhentai",
                };
                sub.push("(m.source = ? AND m.source_id LIKE ? ESCAPE '\\')".to_string());
                vals.push(mapped.to_string().into());
                vals.push(format!("%{}%", escape_like(&caps[2])).into());
            }
            conds.push(format!("({})", sub.join(" OR ")));
        }

        match status.trim().to_ascii_lowercase().as_str() {
            "completed" => conds.push("lt.status = 'COMPLETED'".to_string()),
            "active" => conds.push("lt.status IS NOT NULL AND lt.status NOT IN ('COMPLETED','FAILED','CANCELLED')".to_string()),
            "failed" => conds.push("lt.status IN ('FAILED','CANCELLED')".to_string()),
            "no_telegraph" => conds.push("(COALESCE(cs.chapter_count, 0) = 0 OR COALESCE(cs.uploaded_chapter_count, 0) < COALESCE(cs.chapter_count, 0))".to_string()),
            _ => {}
        }

        let where_sql = if conds.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", conds.join(" AND "))
        };
        let order_sql = match sort {
            "oldest" => "m.created_at ASC, m.id ASC",
            "title" => "m.title COLLATE NOCASE ASC, m.id DESC",
            "chapters" => "COALESCE(cs.chapter_count, 0) DESC, m.created_at DESC, m.id DESC",
            _ => "m.created_at DESC, m.id DESC",
        };

        self.with_conn(|db| {
            let safe_page = page.clamp(1, 1_000_000);
            let safe_size = page_size.clamp(1, 100);
            let offset = safe_page.saturating_sub(1).saturating_mul(safe_size);
            let mut row_vals = vals.clone();
            row_vals.push(safe_size.into());
            row_vals.push(offset.into());

            let sql = format!(
                "{cte} SELECT m.id, m.source, m.source_id, m.title, m.authors, m.tags, m.cover_url, m.index_url, m.created_at, \
                 COALESCE(cs.chapter_count, 0), COALESCE(cs.uploaded_chapter_count, 0), cs.first_telegraph_url, cm.latest_channel_message_id, \
                 lt.id, lt.status, lt.phase, lt.progress, lt.error_code, lt.error, lt.channel_message_id, lt.updated_at, \
                 COUNT(*) OVER() \
                 {base_from} {where_sql} ORDER BY {order_sql} LIMIT ? OFFSET ?"
            );
            let mut stmt = db.prepare(&sql).map_err(db_err)?;
            let mut total_from_window: Option<i64> = None;
            let raw_rows = stmt
                .query_map(params_from_iter(row_vals), |r| {
                    let row_total: i64 = r.get(21)?;
                    if total_from_window.is_none() {
                        total_from_window = Some(row_total);
                    }
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, f64>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, i64>(10)?,
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, Option<i64>>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                        r.get::<_, Option<String>>(15)?,
                        r.get::<_, Option<String>>(16)?,
                        r.get::<_, Option<String>>(17)?,
                        r.get::<_, Option<String>>(18)?,
                        r.get::<_, Option<i64>>(19)?,
                        r.get::<_, Option<f64>>(20)?,
                    ))
                })
                .map_err(db_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(db_err)?;
            drop(stmt);

            let total: i64 = match total_from_window {
                Some(t) => t,
                None if offset > 0 => db
                    .query_row(
                        &format!("{cte} SELECT COUNT(*) {base_from} {where_sql}"),
                        params_from_iter(vals),
                        |r| r.get(0),
                    )
                    .map_err(db_err)?,
                None => 0,
            };

            let manga_ids: Vec<i64> = raw_rows.iter().map(|r| r.0).collect();
            let mut pages_by_manga: BTreeMap<i64, i64> = BTreeMap::new();
            if !manga_ids.is_empty() {
                let ph = vec!["?"; manga_ids.len()].join(",");
                let mut ch_stmt = db
                    .prepare(&format!(
                        "SELECT manga_id, SUM(CASE WHEN json_valid(pages) THEN COALESCE(json_array_length(pages), 0) ELSE 0 END) \
                         FROM chapters WHERE manga_id IN ({ph}) AND pages IS NOT NULL GROUP BY manga_id"
                    ))
                    .map_err(db_err)?;
                for item in ch_stmt
                    .query_map(
                        params_from_iter(manga_ids.into_iter().map(rusqlite::types::Value::from)),
                        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                    )
                    .map_err(db_err)?
                {
                    let (mid, cnt) = item.map_err(db_err)?;
                    pages_by_manga.insert(mid, cnt);
                }
            }

            let items: Vec<Value> = raw_rows
                .into_iter()
                .map(|r| {
                    let latest_task = r.13.map(|tid| {
                        json!({
                            "id": tid,
                            "status": r.14,
                            "phase": r.15,
                            "progress": r.16.unwrap_or_default(),
                            "error_code": r.17,
                            "error": r.18,
                            "channel_message_id": r.19,
                            "updated_at": r.20,
                        })
                    });
                    let preview = r.7.clone().or(r.11);
                    json!({
                        "id": r.0,
                        "source": r.1,
                        "source_id": r.2,
                        "display_id": manga_display_id(&r.1, &r.2),
                        "title": r.3,
                        "authors": decode_json_value(Some(r.4), json!([])),
                        "tags": decode_json_value(Some(r.5), json!([])),
                        "cover_url": r.6,
                        "index_url": r.7,
                        "telegraph_preview_url": preview,
                        "created_at": r.8,
                        "chapter_count": r.9,
                        "uploaded_chapter_count": r.10,
                        "total_pages": pages_by_manga.get(&r.0).copied().unwrap_or(0),
                        "channel_message_id": r.19.or(r.12),
                        "latest_task": latest_task,
                    })
                })
                .collect();

            let total_pages = if total > 0 {
                (total + safe_size - 1) / safe_size
            } else {
                1
            };
            Ok(SearchMangaResult {
                items,
                total,
                page: safe_page,
                page_size: safe_size,
                total_pages,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_library_roundtrip() {
        let raw = include_str!("../../../tests/fixtures/golden/library_v1_sample.json");
        let golden: Value = serde_json::from_str(raw).unwrap();
        let db = Db::open_in_memory().unwrap();
        let stats = db.import_library(&golden, false).unwrap();
        assert_eq!(stats.imported_manga, 1);
        assert_eq!(stats.imported_chapters, 2);
        assert_eq!(stats.imported_tasks, 1);

        let exported = db.export_library().unwrap();
        assert_eq!(exported["manga_count"], 1);
        assert_eq!(exported["mangas"][0]["source"], "jmcomic");
        assert_eq!(exported["mangas"][0]["source_id"], "123456");
        assert_eq!(
            exported["mangas"][0]["chapters"].as_array().unwrap().len(),
            2
        );
    }

    #[test]
    fn dispatch_priority_and_affinity() {
        let db = Db::open_in_memory().unwrap();
        let all: Vec<String> = vec!["jmcomic", "exhentai", "ehentai", "nhentai"]
            .into_iter()
            .map(String::from)
            .collect();
        let only_nh = vec!["nhentai".to_string()];

        let (full, _) = db
            .create_worker_node("full", &all, Some("full-1"), 0)
            .unwrap();
        let (spec, _) = db
            .create_worker_node("nh", &only_nh, Some("nh-1"), 0)
            .unwrap();
        db.record_node_heartbeat(&full.id, "ONLINE", Some(&all), None, None, None)
            .unwrap();
        db.record_node_heartbeat(&spec.id, "ONLINE", Some(&only_nh), None, None, None)
            .unwrap();

        let manga = Manga {
            source: "nhentai".to_string(),
            source_id: "777".to_string(),
            title: "NH Test".to_string(),
            authors: vec![],
            chapters: vec![],
            cover_url: None,
            tags: vec![],
            index_url: None,
        };
        db.submit_task(&manga, 1, 1, None, false).unwrap();

        // Under affinity policy, full node yields fresh NH task to idle specialized NH node
        let c_full = db
            .claim_task(&full.id, None, 120.0, "affinity", 90.0, 10.0)
            .unwrap();
        assert!(c_full.is_none());

        let c_spec = db
            .claim_task(&spec.id, None, 120.0, "affinity", 90.0, 10.0)
            .unwrap();
        assert!(c_spec.is_some());
    }
}
