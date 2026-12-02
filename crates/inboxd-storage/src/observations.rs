//! Partial account observations share the message/FTS index with bounded sync.
//! They never advance a sync cursor or assert coverage/deletion completeness.
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use inboxd_core::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter, types::Value as SqlValue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn error(message: &str) -> CoreError {
    CoreError::new("ObservationError", message)
}
fn sql_error(e: rusqlite::Error) -> CoreError {
    error(&e.to_string())
}
fn text<'a>(v: &'a Value, k: &str) -> CoreResult<&'a str> {
    v[k].as_str()
        .filter(|s| !s.is_empty() && s.len() <= 16000)
        .ok_or_else(|| error("invalid observation field"))
}
// Continuations live in the encrypted owner database, separately from coverage.
pub(crate) fn history_state(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let state: Option<String> = connection
        .query_row(
            "SELECT state_json FROM account_history WHERE platform=? AND account=? AND chat_id=?",
            params![
                text(input, "platform")?,
                text(input, "account")?,
                text(input, "chat_id")?
            ],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    state
        .map(|s| serde_json::from_str(&s).map_err(|_| error("invalid history state")))
        .unwrap_or(Ok(Value::Null))
}
/// Metadata-only source audit, independently counted from the encrypted raw ledger.
pub(crate) fn archive_summary(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let platform = text(input, "platform")?;
    let account = text(input, "account")?;
    let source = text(input, "source_id")?;
    let own = text(input, "self_user_id")?;
    let raw = connection.query_row(
        "SELECT COUNT(*),COUNT(DISTINCT chat_id),COALESCE(SUM(json_extract(message_json,'$.author_id')=?),0),COALESCE(SUM(json_extract(message_json,'$.author_id')=? AND json_extract(message_json,'$.type') IN (1,26)),0),MIN(json_extract(message_json,'$.ts')),MAX(json_extract(message_json,'$.ts')) FROM local_archive_records WHERE platform=? AND account=? AND source_id=?",
        params![own,own,platform,account,source], |r| Ok(json!({"raw_records":r.get::<_,i64>(0)?,"rooms":r.get::<_,i64>(1)?,"self_records":r.get::<_,i64>(2)?,"self_exact_text_records":r.get::<_,i64>(3)?,"earliest_ts":r.get::<_,Option<f64>>(4)?,"latest_ts":r.get::<_,Option<f64>>(5)?}))).map_err(sql_error)?;
    let pages = connection.query_row(
        "SELECT COUNT(*),COALESCE(SUM(event_count),0),COALESCE(SUM(inserted_count),0) FROM local_archive_pages WHERE platform=? AND account=? AND source_id=?",
        params![platform,account,source], |r| Ok(json!({"pages":r.get::<_,i64>(0)?,"acknowledged_events":r.get::<_,i64>(1)?,"canonical_inserted":r.get::<_,i64>(2)?}))).map_err(sql_error)?;
    let mut result = raw;
    result
        .as_object_mut()
        .unwrap()
        .extend(pages.as_object().unwrap().clone());
    result["source_id"] = json!(source);
    Ok(result)
}
pub(crate) fn observe(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let platform = text(input, "platform")?;
    let account = text(input, "account")?;
    let observed = input["observed_at"]
        .as_u64()
        .ok_or_else(|| error("observation order required"))?;
    let rows = input["messages"]
        .as_array()
        .filter(|m| m.len() <= 1000)
        .ok_or_else(|| error("invalid observation page"))?;
    let archive = input.get("local_archive");
    let tx = connection.unchecked_transaction().map_err(sql_error)?;
    if let Some(archive) = archive {
        let previous:Option<(String,i64,i64)>=tx.query_row("SELECT digest,event_count,inserted_count FROM local_archive_pages WHERE platform=? AND account=? AND source_id=? AND page_id=?",params![platform,account,text(&archive["source"],"snapshot_sha256")?,text(archive,"page_id")?],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(sql_error)?;
        if let Some((digest, stored, _)) = previous {
            if digest != text(archive, "digest")? {
                return Err(error("local archive page replay conflict"));
            }
            return Ok(json!({"stored":stored,"changed":0,"inserted":[],"replayed":true}));
        }
    }
    let mut stored = 0;
    let mut changed = 0;
    let mut inserted = Vec::new();
    for row in rows {
        let chat = text(row, "chat_id")?;
        let id = text(row, "id")?;
        let author = row["author_id"]
            .as_str()
            .ok_or_else(|| error("author required"))?;
        let body = row["body"]
            .as_str()
            .filter(|s| s.len() <= 65536)
            .ok_or_else(|| error("body too large"))?;
        if let Some(archive) = archive {
            tx.execute("INSERT OR REPLACE INTO local_archive_records(platform,account,chat_id,msg_id,source_id,page_id,message_json,source_json) VALUES(?,?,?,?,?,?,?,?)",params![platform,account,chat,id,text(&archive["source"],"snapshot_sha256")?,text(archive,"page_id")?,row.to_string(),archive["source"].to_string()]).map_err(sql_error)?;
        }
        // Preserve media/service/deletion presence in the shared context. Only
        // exact native TEXT/REPLY codes supply text; deleted-offset types never
        // become text targets by masking flags. Raw payload stays encrypted.
        let placeholder = if archive.is_some() {
            crate::archive::native_placeholder(row["type"].as_i64())
        } else {
            None
        };
        let Some(body) = inboxd_core::message_body(platform, placeholder.unwrap_or(body)) else {
            continue;
        };
        let body = body.as_str();
        stored += 1;
        let ts = row["ts"]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.)
            .ok_or_else(|| error("invalid timestamp"))?;
        type Existing = (Option<f64>, String, Option<String>, Option<String>, f64);
        let existing: Option<Existing> = tx.query_row(
            "SELECT deleted_at, revision_value, body, author_id, ts FROM messages WHERE platform=? AND account=? AND chat_id=? AND msg_id=?",
            params![platform,account,chat,id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional().map_err(sql_error)?;
        // A local snapshot supplements absent history. Existing canonical
        // observations may contain later edits or confirmed deletion evidence.
        if archive.is_some() && existing.is_some() {
            continue;
        }
        if let Some((deleted, revision, _, _, _)) = &existing {
            if deleted.is_some()
                || revision
                    .strip_prefix("observed:")
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_some_and(|v| v > observed)
            {
                continue;
            }
        }
        if existing
            .as_ref()
            .is_none_or(|(_, _, old_body, old_author, old_ts)| {
                old_body.as_deref() != Some(body)
                    || old_author.as_deref() != Some(author)
                    || *old_ts != ts
            })
        {
            changed += 1;
            if existing.is_none() {
                inserted.push(json!({"chat_id":chat,"id":id}));
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO chats(platform,account,chat_id) VALUES(?,?,?)",
            params![platform, account, chat],
        )
        .map_err(sql_error)?;
        // A display projection may omit replies/attachments/edit metadata. Do
        // not erase richer fields previously collected by a bounded worker.
        tx.execute("INSERT INTO messages(platform,account,chat_id,msg_id,author_id,ts,body,revision_kind,revision_value) VALUES(?,?,?,?,?,?,?,'string',?) ON CONFLICT(platform,account,chat_id,msg_id) DO UPDATE SET author_id=excluded.author_id, ts=excluded.ts, body=excluded.body, revision_kind=excluded.revision_kind, revision_value=excluded.revision_value", params![platform,account,chat,id,author,ts,body,format!("observed:{observed}")]).map_err(sql_error)?;
        if let Some(parent) = row["parent_id"].as_str().filter(|s| !s.is_empty()) {
            tx.execute("UPDATE messages SET parent_msg_id=?,parent_platform=?,parent_account=?,parent_chat_id=? WHERE platform=? AND account=? AND chat_id=? AND msg_id=?",params![parent,platform,account,chat,platform,account,chat,id]).map_err(sql_error)?;
        }
        tx.execute(
            "DELETE FROM messages_fts WHERE platform=? AND account=? AND chat_id=? AND msg_id=?",
            params![platform, account, chat, id],
        )
        .map_err(sql_error)?;
        tx.execute(
            "INSERT INTO messages_fts(platform,account,chat_id,msg_id,body) VALUES(?,?,?,?,?)",
            params![platform, account, chat, id, body],
        )
        .map_err(sql_error)?;
        if let Some(name) = row["author_name"].as_str().filter(|s| !s.is_empty()) {
            tx.execute("INSERT INTO identities(platform,account,identity_id,display_name) VALUES(?,?,?,?) ON CONFLICT(platform,account,identity_id) DO UPDATE SET display_name=excluded.display_name",params![platform,account,author,name]).map_err(sql_error)?;
        }
    }
    if let Some(archive) = archive {
        tx.execute("INSERT INTO local_archive_pages(platform,account,source_id,page_id,digest,event_count,inserted_count,observed_at) VALUES(?,?,?,?,?,?,?,?)",params![platform,account,text(&archive["source"],"snapshot_sha256")?,text(archive,"page_id")?,text(archive,"digest")?,rows.len() as i64,inserted.len() as i64,observed as i64]).map_err(sql_error)?;
        let evidence = json!({"status":"known","source":"authenticated_adapter","self_id":text(archive,"self_user_id")?,"observed_at":observed as f64/1_000_000.});
        tx.execute("INSERT INTO account_self(platform,account,evidence_json,observed_at) VALUES(?,?,?,?) ON CONFLICT(platform,account) DO UPDATE SET evidence_json=excluded.evidence_json,observed_at=excluded.observed_at",params![platform,account,evidence.to_string(),observed as f64/1_000_000.]).map_err(sql_error)?;
    }
    if let Some(checkpoint) = input.get("history_checkpoint") {
        let room = text(input, "chat_id")?;
        let current: Option<String> = tx.query_row("SELECT state_json FROM account_history WHERE platform=? AND account=? AND chat_id=?",params![platform,account,room],|r|r.get(0)).optional().map_err(sql_error)?;
        let previous: Value = current
            .map(|s| serde_json::from_str(&s).map_err(|_| error("invalid history state")))
            .transpose()?
            .unwrap_or(Value::Null);
        if previous != input["expected_history_checkpoint"] {
            return Err(error("history checkpoint conflict"));
        }
        if !checkpoint.is_object() || checkpoint.to_string().len() > 1_000_000 {
            return Err(error("invalid history checkpoint"));
        }
        tx.execute("INSERT INTO account_history(platform,account,chat_id,state_json) VALUES(?,?,?,?) ON CONFLICT(platform,account,chat_id) DO UPDATE SET state_json=excluded.state_json",params![platform,account,room,checkpoint.to_string()]).map_err(sql_error)?;
    }
    tx.commit().map_err(sql_error)?;
    Ok(json!({"stored":stored,"changed":changed,"inserted":inserted}))
}

/// Only daemon-validated authoritative provider deletions reach this operation.
/// A tombstone for an unseen ID also prevents a delayed history read resurrecting it.
pub(crate) fn delete(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let platform = text(input, "platform")?;
    let account = text(input, "account")?;
    let chat = text(input, "chat_id")?;
    let at = input["deleted_at"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > 0.)
        .ok_or_else(|| error("deletion time required"))?;
    let ids = input["ids"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 1000)
        .ok_or_else(|| error("invalid deletion IDs"))?;
    let tx = connection.unchecked_transaction().map_err(sql_error)?;
    let mut changed = 0;
    tx.execute(
        "INSERT OR IGNORE INTO chats(platform,account,chat_id) VALUES(?,?,?)",
        params![platform, account, chat],
    )
    .map_err(sql_error)?;
    for id in ids {
        let id = id
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 16000)
            .ok_or_else(|| error("invalid deletion ID"))?;
        changed += tx.execute("INSERT INTO messages(platform,account,chat_id,msg_id,ts,body,deleted_at,revision_kind,revision_value) VALUES(?,?,?,?,?,NULL,?,'string','unversioned') ON CONFLICT(platform,account,chat_id,msg_id) DO UPDATE SET body=NULL,deleted_at=excluded.deleted_at,attachments_json='[]' WHERE messages.deleted_at IS NULL", params![platform,account,chat,id,at,at]).map_err(sql_error)?;
        tx.execute(
            "DELETE FROM messages_fts WHERE platform=? AND account=? AND chat_id=? AND msg_id=?",
            params![platform, account, chat, id],
        )
        .map_err(sql_error)?;
    }
    tx.commit().map_err(sql_error)?;
    Ok(json!({"changed":changed}))
}

pub(crate) fn search(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let platform = text(input, "platform")?;
    let account = text(input, "account")?;
    let query = text(input, "query")?;
    let chat = input["chat_id"].as_str();
    let interval = input
        .get("interval")
        .cloned()
        .unwrap_or(json!({"from_ts":0,"to_ts":9007199254740991u64}));
    let from = interval["from_ts"]
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(|| error("invalid interval"))?;
    let to = interval["to_ts"]
        .as_f64()
        .filter(|n| n.is_finite() && *n > from)
        .ok_or_else(|| error("invalid interval"))?;
    let limit = input
        .get("limit")
        .map_or(Some(50), Value::as_u64)
        .filter(|n| (1..=80).contains(n))
        .ok_or_else(|| error("invalid limit"))? as usize;
    let scope = json!(format!(
        "{:x}",
        Sha256::digest(
            json!([platform, account, chat, query, interval, "local"])
                .to_string()
                .as_bytes()
        )
    ));
    let mut filter = String::from(
        "m.platform=? AND m.account=? AND m.ts>=? AND m.ts<? AND m.deleted_at IS NULL",
    );
    let mut args = vec![
        SqlValue::from(platform.to_owned()),
        SqlValue::from(account.to_owned()),
        SqlValue::Real(from),
        SqlValue::Real(to),
    ];
    if let Some(chat) = &chat {
        filter.push_str(" AND m.chat_id=?");
        args.push((*chat).to_owned().into());
    }
    if let Some(cursor) = input.get("cursor") {
        let raw = cursor
            .as_str()
            .filter(|s| s.len() <= 4096)
            .ok_or_else(|| error("invalid cursor"))?;
        let decoded = URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|_| error("invalid cursor"))?;
        let value: Value = serde_json::from_slice(&decoded).map_err(|_| error("invalid cursor"))?;
        if value["scope"] != scope {
            return Err(error("cursor scope mismatch"));
        }
        let ts = value["ts"]
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| error("invalid cursor"))?;
        filter.push_str(" AND (m.ts < ? OR (m.ts = ? AND (m.chat_id,m.msg_id) > (?,?)))");
        args.extend([
            SqlValue::Real(ts),
            SqlValue::Real(ts),
            text(&value, "chat_id")?.to_owned().into(),
            text(&value, "msg_id")?.to_owned().into(),
        ]);
    }
    let table = if query.chars().count() >= 3 {
        filter.push_str(" AND messages_fts MATCH ? AND messages_fts.platform=m.platform AND messages_fts.account=m.account AND messages_fts.chat_id=m.chat_id AND messages_fts.msg_id=m.msg_id");
        args.push(format!("\"{}\"", query.replace('"', "\"\"")).into());
        "messages_fts CROSS JOIN messages m"
    } else {
        filter.push_str(" AND m.body LIKE ? ESCAPE '\\'");
        args.push(
            format!(
                "%{}%",
                query
                    .replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
            .into(),
        );
        "messages m"
    };
    args.push(SqlValue::Integer((limit + 1) as i64));
    let sql = format!(
        "SELECT m.chat_id,m.msg_id,m.author_id,m.ts,m.body,m.edited_at,i.display_name FROM {table} LEFT JOIN identities i ON i.platform=m.platform AND i.account=m.account AND i.identity_id=m.author_id WHERE {filter} ORDER BY m.ts DESC,m.chat_id,m.msg_id LIMIT ?"
    );
    let mut statement = connection.prepare(&sql).map_err(sql_error)?;
    let rows = statement.query_map(params_from_iter(args),|r|Ok(json!({"platform":platform,"account":account,"chat_id":r.get::<_,String>(0)?,"msg_id":r.get::<_,String>(1)?,"author_id":r.get::<_,Option<String>>(2)?,"ts":r.get::<_,f64>(3)?,"body":r.get::<_,String>(4)?,"edited_at":r.get::<_,Option<f64>>(5)?,"author_name":r.get::<_,Option<String>>(6)?}))).map_err(sql_error)?.collect::<Result<Vec<_>,_>>().map_err(sql_error)?;
    let mut messages = Vec::new();
    let mut bytes = 0;
    for row in rows.iter().take(limit) {
        let size = serde_json::to_vec(row)
            .map_err(|_| error("invalid message"))?
            .len();
        if bytes + size > 48000 {
            if messages.is_empty() {
                return Err(error("stored message exceeds response budget"));
            }
            break;
        }
        bytes += size;
        messages.push(row.clone());
    }
    let next = if rows.len() > messages.len() {
        let row = messages.last().ok_or_else(|| error("empty page"))?;
        Some(URL_SAFE_NO_PAD.encode(json!({"scope":scope,"ts":row["ts"],"chat_id":row["chat_id"],"msg_id":row["msg_id"]}).to_string()))
    } else {
        None
    };
    // Account-wide partial observations do not establish interval completeness.
    Ok(
        json!({"messages":messages,"next_cursor":next,"source":"local","semantics":"substring","coverage":{"covered":[],"gaps":[{"interval":interval,"reason":"unknown"}],"limits":[],"freshness":[]}}),
    )
}

/// Remove old revision-only feed rows, without interpreting their target logId.
pub(crate) fn repair_internal_feeds(connection: &Connection) -> CoreResult<()> {
    let tx = connection.unchecked_transaction().map_err(sql_error)?;
    let rows = {
        let mut stmt = tx.prepare("SELECT account,chat_id,msg_id,body FROM messages WHERE platform='kakao' AND deleted_at IS NULL AND ltrim(body) LIKE '{%'").map_err(sql_error)?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?
    };
    for (account, chat, id, body) in rows {
        let normalized = inboxd_core::message_body("kakao", &body);
        if normalized.as_deref() == Some(body.as_str()) {
            continue;
        }
        tx.execute("DELETE FROM messages_fts WHERE platform='kakao' AND account=? AND chat_id=? AND msg_id=?",params![account,chat,id]).map_err(sql_error)?;
        if let Some(text) = normalized {
            tx.execute("UPDATE messages SET body=? WHERE platform='kakao' AND account=? AND chat_id=? AND msg_id=?",params![text,account,chat,id]).map_err(sql_error)?;
            tx.execute("INSERT INTO messages_fts(platform,account,chat_id,msg_id,body) VALUES('kakao',?,?,?,?)",params![account,chat,id,text]).map_err(sql_error)?;
        } else {
            tx.execute("DELETE FROM messages WHERE platform='kakao' AND account=? AND chat_id=? AND msg_id=?",params![account,chat,id]).map_err(sql_error)?;
        }
    }
    tx.commit().map_err(sql_error)?;
    Ok(())
}

fn numeric_id(value: &str) -> Option<&str> {
    if value.is_empty() || value.len() > 64 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(value.trim_start_matches('0'))
}
fn read_through(value: &Value) -> Option<&str> {
    value["read_through"].as_str().and_then(numeric_id)
}
pub(crate) fn directory_unread(connection: &Connection, input: &Value) -> CoreResult<Value> {
    let rows = input["chats"]
        .as_array()
        .filter(|v| v.len() <= 20_000)
        .ok_or_else(|| error("invalid unread evidence batch"))?;
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| error("clock error"))?
        .as_secs_f64();
    let tx = connection.unchecked_transaction().map_err(sql_error)?;
    for row in rows {
        let (p, a, c) = (
            text(row, "platform")?,
            text(row, "account")?,
            text(row, "chat_id")?,
        );
        let previous:Option<(String,f64)>=tx.query_row("SELECT evidence_json,observed_at FROM unread_evidence WHERE platform=? AND account=? AND chat_id=?",params![p,a,c],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(sql_error)?;
        let old = previous
            .as_ref()
            .and_then(|(raw, _)| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or(Value::Null);
        let previous_cursor = read_through(&old);
        let supplied_cursor = read_through(row);
        if let (Some(old), Some(new)) = (previous_cursor, supplied_cursor) {
            if (new.len(), new) < (old.len(), old) {
                continue;
            }
        }
        let cursor = supplied_cursor.or(previous_cursor);
        let cursor_advanced = cursor != previous_cursor;
        let same = previous
            .as_ref()
            .and_then(|(raw, _)| serde_json::from_str::<Value>(raw).ok())
            .is_some_and(|old| {
                old["status"]
                    == if row["unread_count"].is_u64() {
                        "known"
                    } else {
                        "unknown"
                    }
                    && old["count"] == row["unread_count"]
                    && !cursor_advanced
            });
        let observed_at = if same {
            previous.as_ref().unwrap().1
        } else {
            at
        };
        let mut value = if let Some(count) = row["unread_count"].as_u64() {
            json!({"chat":{"platform":p,"account":a,"chat_id":c},"status":"known","source":"platform","count":count,"observed_at":observed_at})
        } else {
            json!({"chat":{"platform":p,"account":a,"chat_id":c},"status":"unknown","source":"unknown","count":null,"reason":"unsupported","observed_at":observed_at})
        };
        if let Some(cursor) = cursor {
            value["read_through"] = json!(if cursor.is_empty() { "0" } else { cursor });
        }
        if same && old["read_all_operation_id"].is_string() {
            value["read_all_operation_id"] = old["read_all_operation_id"].clone();
        }
        tx.execute("INSERT INTO unread_evidence(platform,account,chat_id,evidence_json,observed_at) VALUES(?,?,?,?,?) ON CONFLICT(platform,account,chat_id) DO UPDATE SET evidence_json=excluded.evidence_json,observed_at=excluded.observed_at",params![p,a,c,value.to_string(),observed_at]).map_err(sql_error)?;
    }
    tx.commit().map_err(sql_error)?;
    Ok(json!({"stored":rows.len()}))
}
