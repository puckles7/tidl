//! Move completed markdown/note items into a dedicated Done file (backlog
//! #170).
//!
//! When a `done_scopes` row maps a markdown source or note collection to a
//! markdown source's Done file, completing an item strips its `#task`/`#await`
//! tag/token from the origin and appends a readable `- [x] … #done/…` line to
//! the Done file. The done row is then indexed like any other `#done` tag, so
//! the Done screen tracks it.
//!
//! The origin record is gone, so re-opening relies on `done_moves.origin_ref`,
//! a JSON locator recorded here. Re-open restores the active tag/token at its
//! origin and removes the Done-file line again. Calendar tasks are deliberately
//! out of scope: their completed VTODOs do not clutter a user file.

use std::path::Path;

use chrono::NaiveDate;
use leptos::prelude::ServerFnError;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::ssr_types::{GitCommitPusher, MarkdownSyncTrigger};

/// Where a scope's completed items are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MoveTarget {
    pub source_id: i64,
    /// Path relative to the target source's root.
    pub file: String,
}

/// The origin locator stored in `done_moves.origin_ref` so a moved item can be
/// restored. `origin` is `"markdown"` or `"note"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct OriginRef {
    pub origin: String,
    #[serde(default)]
    pub source_id: Option<i64>,
    #[serde(default)]
    pub rel_path: Option<String>,
    #[serde(default)]
    pub note_id: Option<i64>,
    /// 1-based line the item sat on when it was moved.
    pub line: usize,
    /// The line's text after the tag/token was stripped (used to find it again
    /// when the line number has shifted).
    #[serde(default)]
    pub text: String,
    /// The exact active tag/token to restore.
    pub active_tag: String,
}

/// Normalise a Done-file path: relative, `.md`, no `..` traversal.
pub(crate) fn normalize_done_file(raw: &str) -> Result<String, String> {
    let raw = raw.trim().replace('\\', "/");
    if raw.is_empty() {
        return Err("Done file path cannot be empty".into());
    }
    if raw.starts_with('/') || raw.starts_with("//") || raw.chars().nth(1) == Some(':') {
        return Err("Done file path must be relative to the source".into());
    }
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if parts.is_empty() || parts.contains(&"..") {
        return Err("Done file path cannot contain '..'".into());
    }
    if !parts
        .last()
        .map(|f| f.to_ascii_lowercase().ends_with(".md"))
        .unwrap_or(false)
    {
        return Err("Done file must be a .md file".into());
    }
    Ok(parts.join("/"))
}

/// The markdown source / Done file a scope moves into, if configured and the
/// target source still exists, is enabled and is owned by `username`.
pub(crate) async fn move_target(
    pool: &SqlitePool,
    username: &str,
    origin: &str,
    scope_id: &str,
) -> Result<Option<MoveTarget>, ServerFnError> {
    use sqlx::Row;

    if origin == "caldav" {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT move_to_source_id, move_to_file FROM done_scopes \
         WHERE username = ? AND origin = ? AND scope_id = ?",
    )
    .bind(username)
    .bind(origin)
    .bind(scope_id)
    .fetch_optional(pool)
    .await
    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some(source_id) = row
        .try_get::<Option<i64>, _>("move_to_source_id")
        .unwrap_or_default()
    else {
        return Ok(None);
    };

    // The target must still exist and be writable by this user.
    let exists: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM markdown_sources WHERE id = ? AND username = ? AND enabled = 1",
    )
    .bind(source_id)
    .bind(username)
    .fetch_optional(pool)
    .await
    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    if exists.is_none() {
        return Ok(None);
    }

    let file = row
        .try_get::<String, _>("move_to_file")
        .ok()
        .and_then(|f| normalize_done_file(&f).ok())
        .unwrap_or_else(crate::types::default_done_file);
    Ok(Some(MoveTarget { source_id, file }))
}

/// A markdown source's row for reading/writing files.
struct SourceCfg {
    id: i64,
    source_type: String,
    config: serde_json::Value,
}

async fn load_source(
    pool: &SqlitePool,
    username: &str,
    source_id: i64,
) -> Result<SourceCfg, ServerFnError> {
    use sqlx::Row;

    let row = sqlx::query(
        "SELECT type, config FROM markdown_sources \
         WHERE id = ? AND username = ? AND enabled = 1",
    )
    .bind(source_id)
    .bind(username)
    .fetch_optional(pool)
    .await
    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?
    .ok_or_else(|| ServerFnError::new("Markdown source not found"))?;
    let source_type: String = row.try_get("type").unwrap_or_default();
    let config_json: String = row.try_get("config").unwrap_or_default();
    let config: serde_json::Value = serde_json::from_str(&config_json).unwrap_or_default();
    Ok(SourceCfg {
        id: source_id,
        source_type,
        config,
    })
}

fn source_base(cfg: &SourceCfg, data_dir: &Path) -> Result<std::path::PathBuf, ServerFnError> {
    super::files::resolve_markdown_source_dir(&cfg.source_type, &cfg.config, cfg.id, data_dir)
        .ok_or_else(|| ServerFnError::new("Invalid markdown source config"))
}

async fn read_file(path: &Path) -> Result<Option<String>, ServerFnError> {
    match tokio::fs::read_to_string(path).await {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ServerFnError::new(format!("Cannot read file: {e}"))),
    }
}

/// One file write destined for a markdown source.
struct FileWrite {
    source: SourceCfg,
    rel_path: String,
    content: String,
}

/// Write every file atomically, then push/trigger each affected source once.
async fn write_files(
    data_dir: &Path,
    git_pusher: &GitCommitPusher,
    md_trigger: &MarkdownSyncTrigger,
    writes: Vec<FileWrite>,
) -> Result<(), ServerFnError> {
    let mut by_source: std::collections::HashMap<i64, (String, Vec<String>)> =
        std::collections::HashMap::new();
    for w in writes {
        let base = source_base(&w.source, data_dir)?;
        let abs = base.join(&w.rel_path);
        if let Some(parent) = abs.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| ServerFnError::new(format!("Create dir failed: {e}")))?;
        }
        let tmp = {
            let mut p = abs.clone();
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            p.set_file_name(format!(".{name}.tmp"));
            p
        };
        tokio::fs::write(&tmp, w.content.as_bytes())
            .await
            .map_err(|e| ServerFnError::new(format!("Write failed: {e}")))?;
        tokio::fs::rename(&tmp, &abs)
            .await
            .map_err(|e| ServerFnError::new(format!("Rename failed: {e}")))?;
        by_source
            .entry(w.source.id)
            .or_insert_with(|| (w.source.source_type.clone(), Vec::new()))
            .1
            .push(w.rel_path);
    }
    for (source_id, (source_type, paths)) in by_source {
        if source_type == "git" {
            git_pusher.0(source_id, paths)
                .await
                .map_err(|e| ServerFnError::new(format!("Git push failed: {e}")))?;
        }
        let _ = md_trigger.0.send(source_id);
    }
    Ok(())
}

// ── Pure text helpers ────────────────────────────────────────────────────────

fn newline_of(content: &str) -> &'static str {
    if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

fn split_ending(segment: &str) -> (&str, &str) {
    if let Some(rest) = segment.strip_suffix("\r\n") {
        (rest, "\r\n")
    } else if let Some(rest) = segment.strip_suffix('\n') {
        (rest, "\n")
    } else {
        (segment, "")
    }
}

/// The `idx`-th (0-based) line of `content` without its line ending.
fn line_at(content: &str, idx: usize) -> Option<&str> {
    content
        .split_inclusive('\n')
        .nth(idx)
        .map(|s| split_ending(s).0)
}

/// Replace or drop one line, preserving the file's line-ending style.
fn replace_or_drop_line(content: &str, idx: usize, new_line: Option<&str>) -> String {
    let mut out = String::with_capacity(content.len());
    for (i, seg) in content.split_inclusive('\n').enumerate() {
        let (body, ending) = split_ending(seg);
        if i == idx {
            if let Some(line) = new_line {
                out.push_str(line);
                out.push_str(ending);
            }
        } else {
            out.push_str(body);
            out.push_str(ending);
        }
    }
    out
}

/// Append `line` to `content`, returning the new content and the appended
/// line's 1-based number.
fn append_line(content: &str, line: &str) -> (String, usize) {
    let newline = newline_of(content);
    let mut out = String::with_capacity(content.len() + line.len() + 2);
    out.push_str(content);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(newline);
    }
    out.push_str(line);
    let line_no = out.split('\n').count();
    out.push_str(newline);
    (out, line_no)
}

/// A line that carries no content once indentation, a list marker and an
/// optional `[ ]`/`[x]` checkbox are removed — such a line is dropped rather
/// than left as an orphan bullet.
fn line_is_effectively_empty(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    let after_marker = match t.as_bytes()[0] {
        b'-' | b'*' | b'+' => t[1..].trim_start(),
        _ => return false,
    };
    let after_checkbox = if after_marker.starts_with('[') {
        match after_marker.find(']') {
            Some(i) if i <= 2 => after_marker[i + 1..].trim_start(),
            _ => after_marker,
        }
    } else {
        after_marker
    };
    after_checkbox.is_empty()
}

/// Build the readable Done-file line: a checked bullet with the item's text
/// (falling back to its title when the origin line held only the tag) and the
/// rich `#done` tag.
pub(crate) fn done_log_line(stripped: &str, fallback_title: &str, done_tag: &str) -> String {
    let mut text = stripped.trim();
    for prefix in ["- ", "* ", "+ "] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim_start();
            break;
        }
    }
    for prefix in ["[ ] ", "[x] ", "[X] ", "[ ]", "[x]", "[X]"] {
        if let Some(rest) = text.strip_prefix(prefix) {
            text = rest.trim_start();
            break;
        }
    }
    let text = if text.is_empty() {
        fallback_title.trim()
    } else {
        text
    };
    if text.is_empty() {
        format!("- [x] {done_tag}")
    } else {
        format!("- [x] {text} {done_tag}")
    }
}

/// Build a log line without copying a *second* active tag (another task sharing
/// the origin line) into the Done file, which would resurface there as an open
/// task. Falls back to the completed item's title.
fn done_log_line_for(stripped: &str, slug: &str, done_tag: &str) -> String {
    let title = tidl_markdown::slug_to_title(slug);
    if tidl_markdown::contains_active_tag(stripped) {
        done_log_line("", &title, done_tag)
    } else {
        done_log_line(stripped, &title, done_tag)
    }
}

/// Find the line to restore an item to: the preferred 0-based index when its
/// text still matches, else any line with the same text.
fn find_restore_line(content: &str, preferred: usize, text: &str) -> Option<usize> {
    let want = text.trim();
    if let Some(line) = line_at(content, preferred) {
        if line.trim() == want {
            return Some(preferred);
        }
    }
    content
        .split_inclusive('\n')
        .position(|seg| split_ending(seg).0.trim() == want)
}

/// Restore `tag` onto the line at `idx` (appending it, or replacing an empty
/// line with just the tag). A line that already carries the tag is left alone.
fn insert_tag_on_line(content: &str, idx: usize, tag: &str) -> String {
    let line = line_at(content, idx).unwrap_or("").trim_end();
    if line.contains(tag) {
        return content.to_string();
    }
    let new_line = if line.trim().is_empty() {
        tag.to_string()
    } else {
        format!("{line} {tag}")
    };
    replace_or_drop_line(content, idx, Some(&new_line))
}

/// Insert `line` as a new 0-based line at `idx`, preserving the file's line
/// endings. An `idx` past the end appends (keeping a trailing newline when the
/// original content had one).
fn insert_line_at(content: &str, idx: usize, line: &str) -> String {
    let newline = newline_of(content);
    let mut out = String::with_capacity(content.len() + line.len() + 1);
    let mut inserted = false;
    for (i, seg) in content.split_inclusive('\n').enumerate() {
        if i == idx {
            out.push_str(line);
            out.push_str(newline);
            inserted = true;
        }
        out.push_str(seg);
    }
    if !inserted {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(newline);
        }
        out.push_str(line);
        if content.ends_with('\n') {
            out.push_str(newline);
        }
    }
    out
}

/// Remove the first line whose trimmed content equals `text`.
fn remove_line_by_text(content: &str, text: &str) -> Option<String> {
    let want = text.trim();
    let idx = content
        .split_inclusive('\n')
        .position(|seg| split_ending(seg).0.trim() == want)?;
    Some(replace_or_drop_line(content, idx, None))
}

/// Remove the first line containing `needle` (fallback when the exact log line
/// was edited).
fn remove_line_containing(content: &str, needle: &str) -> Option<String> {
    let idx = content
        .split_inclusive('\n')
        .position(|seg| split_ending(seg).0.contains(needle))?;
    Some(replace_or_drop_line(content, idx, None))
}

/// Restore a moved item's active tag/token. Prefer the original line (or the
/// same text if it moved), and fall back to inserting the original line back at
/// its recorded position — so a file/note edited meanwhile still gets the item
/// where it came from.
fn restore_content(content: &str, origin_ref: &OriginRef) -> String {
    let preferred = origin_ref.line.saturating_sub(1);
    if let Some(idx) = find_restore_line(content, preferred, &origin_ref.text) {
        return insert_tag_on_line(content, idx, &origin_ref.active_tag);
    }
    let line = if origin_ref.text.trim().is_empty() {
        origin_ref.active_tag.clone()
    } else {
        format!("{} {}", origin_ref.text.trim_end(), origin_ref.active_tag)
    };
    insert_line_at(content, preferred, &line)
}

// ── Moving ───────────────────────────────────────────────────────────────────

/// Move a completed markdown item into `target`. Strips the active tag from
/// `rel_path` (dropping the line when nothing but the tag remains) and appends
/// a readable done line to the target Done file.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn move_markdown_item(
    pool: &SqlitePool,
    username: &str,
    data_dir: &Path,
    git_pusher: &GitCommitPusher,
    md_trigger: &MarkdownSyncTrigger,
    source_id: i64,
    rel_path: &str,
    line_idx: usize,
    ordinal: usize,
    target: &MoveTarget,
    completed: NaiveDate,
) -> Result<(), ServerFnError> {
    let origin_cfg = load_source(pool, username, source_id).await?;
    let target_cfg = load_source(pool, username, target.source_id).await?;
    let origin_base = source_base(&origin_cfg, data_dir)?;
    let content = tokio::fs::read_to_string(origin_base.join(rel_path))
        .await
        .map_err(|e| ServerFnError::new(format!("Cannot read file: {e}")))?;

    let line = line_at(&content, line_idx)
        .ok_or_else(|| ServerFnError::new("Markdown line no longer exists"))?
        .to_string();
    let active_tag = tidl_markdown::active_tag_at(&line, ordinal)
        .ok_or_else(|| ServerFnError::new("Task tag no longer exists"))?;
    let done_tag = tidl_markdown::done_tag_at(&line, completed, ordinal)
        .ok_or_else(|| ServerFnError::new("Task tag no longer exists"))?;
    let stripped = tidl_markdown::remove_tag_at(&line, ordinal, false)
        .ok_or_else(|| ServerFnError::new("Task tag no longer exists"))?;
    let slug = active_tag.rsplit('/').next().unwrap_or("");
    let log_line = done_log_line_for(&stripped, slug, &done_tag);

    // The origin line minus the tag, or dropped when only the tag was there.
    let origin_content = replace_or_drop_line(
        &content,
        line_idx,
        (!line_is_effectively_empty(&stripped)).then_some(stripped.as_str()),
    );

    let same_file = source_id == target.source_id && rel_path == target.file;
    let log_ordinal = tidl_markdown::scan_done_tags(&log_line)
        .last()
        .map(|t| t.ordinal)
        .unwrap_or(0);
    let (done_key, writes) = if same_file {
        let (new_content, line_no) = append_line(&origin_content, &log_line);
        (
            format!("md:{source_id}:{rel_path}:{line_no}:{log_ordinal}"),
            vec![FileWrite {
                source: origin_cfg,
                rel_path: rel_path.to_string(),
                content: new_content,
            }],
        )
    } else {
        let target_base = source_base(&target_cfg, data_dir)?;
        let existing = read_file(&target_base.join(&target.file))
            .await?
            .unwrap_or_default();
        let seed = if existing.trim().is_empty() {
            "# Done\n\n".to_string()
        } else {
            existing
        };
        let (new_target, line_no) = append_line(&seed, &log_line);
        (
            format!(
                "md:{}:{}:{}:{}",
                target.source_id, target.file, line_no, log_ordinal
            ),
            vec![
                FileWrite {
                    source: target_cfg,
                    rel_path: target.file.clone(),
                    content: new_target,
                },
                FileWrite {
                    source: origin_cfg,
                    rel_path: rel_path.to_string(),
                    content: origin_content,
                },
            ],
        )
    };

    write_files(data_dir, git_pusher, md_trigger, writes).await?;

    let origin_ref = OriginRef {
        origin: "markdown".into(),
        source_id: Some(source_id),
        rel_path: Some(rel_path.to_string()),
        note_id: None,
        line: line_idx + 1,
        text: stripped.clone(),
        active_tag,
    };
    record_move(
        pool,
        username,
        &done_key,
        &origin_ref,
        &done_tag,
        &log_line,
        target,
    )
    .await
}

/// Move a completed note token into `target`. Strips the token from the note
/// (dropping the line when nothing else remains) and appends a readable done
/// line to the target Done file.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn move_note_item(
    pool: &SqlitePool,
    username: &str,
    data_dir: &Path,
    git_pusher: &GitCommitPusher,
    md_trigger: &MarkdownSyncTrigger,
    note_id: i64,
    line: usize,
    ordinal: usize,
    target: &MoveTarget,
    completed: NaiveDate,
) -> Result<(), ServerFnError> {
    use crate::note_tokens::{
        format_done, remove_token_at, scan_note_tokens, DoneOriginal, ScannedTokenKind,
    };

    let text: Option<String> = sqlx::query_scalar("SELECT text FROM notes WHERE id = ?")
        .bind(note_id)
        .fetch_optional(pool)
        .await
        .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    let text = text.ok_or_else(|| ServerFnError::new("Note not found"))?;
    let token = scan_note_tokens(&text)
        .into_iter()
        .filter(|t| t.line == line)
        .nth(ordinal)
        .ok_or_else(|| ServerFnError::new("Note task no longer exists"))?;
    let (done_tag, slug) = match &token.kind {
        ScannedTokenKind::Task { priority, slug } => (
            format_done(
                completed,
                &DoneOriginal::Task {
                    priority: *priority,
                },
                slug,
            ),
            slug.clone(),
        ),
        ScannedTokenKind::Await { date, slug } => (
            format_done(completed, &DoneOriginal::Await { date: *date }, slug),
            slug.clone(),
        ),
        ScannedTokenKind::Done { .. } => {
            return Err(ServerFnError::new("Item is already completed"))
        }
    };
    let active_tag = token.raw(&text).to_string();

    // The token's line, minus the token, for the readable log line.
    let line_start = text[..token.start].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[token.start..]
        .find('\n')
        .map(|i| token.start + i)
        .unwrap_or(text.len());
    let before = &text[line_start..token.start];
    let mut after = &text[token.end..line_end];
    // Collapse the doubled space at the seam, matching `remove_token_at`.
    if (before.is_empty() || before.ends_with(' ')) && after.starts_with(' ') {
        after = &after[1..];
    }
    let stripped_line = format!("{before}{after}");
    let log_line = done_log_line_for(&stripped_line, &slug, &done_tag);

    let new_text =
        remove_token_at(&text, line, ordinal).ok_or_else(|| ServerFnError::new("Token removed"))?;

    // Write the Done-file line first: if the origin update then fails, the
    // item is duplicated (recoverable) rather than lost.
    let target_cfg = load_source(pool, username, target.source_id).await?;
    let target_base = source_base(&target_cfg, data_dir)?;
    let existing = read_file(&target_base.join(&target.file))
        .await?
        .unwrap_or_default();
    let seed = if existing.trim().is_empty() {
        "# Done\n\n".to_string()
    } else {
        existing
    };
    let (new_target, line_no) = append_line(&seed, &log_line);
    write_files(
        data_dir,
        git_pusher,
        md_trigger,
        vec![FileWrite {
            source: target_cfg,
            rel_path: target.file.clone(),
            content: new_target,
        }],
    )
    .await?;

    // Update the note body and rebuild its inline-task events in one
    // transaction. The moved token is now gone, and any later tokens may have
    // shifted line numbers if the emptied line was dropped.
    let mut tx = pool
        .begin()
        .await
        .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    let calendar_name: Option<String> =
        sqlx::query_scalar("SELECT calendar_name FROM notes WHERE id = ?")
            .bind(note_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    sqlx::query("UPDATE notes SET text = ?, updated_at = datetime('now') WHERE id = ?")
        .bind(&new_text)
        .bind(note_id)
        .execute(&mut *tx)
        .await
        .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    super::notes::sync_note_tokens(
        &mut tx,
        username,
        note_id,
        calendar_name.as_deref(),
        &new_text,
    )
    .await?;
    tx.commit()
        .await
        .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;

    let origin_ref = OriginRef {
        origin: "note".into(),
        source_id: None,
        rel_path: None,
        note_id: Some(note_id),
        line,
        text: stripped_line.clone(),
        active_tag,
    };
    let done_key = format!(
        "md:{}:{}:{}:{}",
        target.source_id,
        target.file,
        line_no,
        tidl_markdown::scan_done_tags(&log_line)
            .last()
            .map(|t| t.ordinal)
            .unwrap_or(0)
    );
    record_move(
        pool,
        username,
        &done_key,
        &origin_ref,
        &done_tag,
        &log_line,
        target,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn record_move(
    pool: &SqlitePool,
    username: &str,
    done_key: &str,
    origin_ref: &OriginRef,
    done_tag: &str,
    done_line: &str,
    target: &MoveTarget,
) -> Result<(), ServerFnError> {
    let json = serde_json::to_string(origin_ref)
        .map_err(|e| ServerFnError::new(format!("Cannot encode origin: {e}")))?;
    let scope_id = origin_ref
        .source_id
        .or(origin_ref.note_id)
        .map(|v| v.to_string())
        .unwrap_or_default();
    sqlx::query(
        "INSERT INTO done_moves \
         (username, done_key, origin, origin_scope_id, origin_note_id, origin_ref, done_tag, \
          done_line, target_source_id, done_file) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(username, done_key) DO UPDATE SET \
           origin = excluded.origin, origin_scope_id = excluded.origin_scope_id, \
           origin_note_id = excluded.origin_note_id, origin_ref = excluded.origin_ref, \
           done_tag = excluded.done_tag, done_line = excluded.done_line, \
           target_source_id = excluded.target_source_id, done_file = excluded.done_file",
    )
    .bind(username)
    .bind(done_key)
    .bind(&origin_ref.origin)
    .bind(scope_id)
    .bind(origin_ref.note_id)
    .bind(json)
    .bind(done_tag)
    .bind(done_line)
    .bind(target.source_id)
    .bind(&target.file)
    .execute(pool)
    .await
    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    Ok(())
}

// ── Re-opening ───────────────────────────────────────────────────────────────

/// Restore a moved item to its origin and remove the Done-file line again.
/// Returns `false` when `done_key` has no matching move (the item was never
/// moved, so the caller should use the normal in-place re-open).
pub(crate) async fn reopen_moved_item(
    pool: &SqlitePool,
    username: &str,
    data_dir: &Path,
    git_pusher: &GitCommitPusher,
    md_trigger: &MarkdownSyncTrigger,
    done_key: &str,
) -> Result<bool, ServerFnError> {
    use sqlx::Row;

    let mut row = sqlx::query(
        "SELECT done_key, origin, origin_ref, done_tag, done_line, target_source_id, done_file \
         FROM done_moves WHERE username = ? AND done_key = ?",
    )
    .bind(username)
    .bind(done_key)
    .fetch_optional(pool)
    .await
    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;

    // The Done file may have been edited, shifting the recorded line. Fall
    // back to matching the literal line recorded in the move.
    if row.is_none() {
        if let Some(u) = crate::types::MarkdownUid::parse(done_key) {
            if let Some(source_id) = u.source_id_i64() {
                if let Ok(cfg) = load_source(pool, username, source_id).await {
                    if let Ok(base) = source_base(&cfg, data_dir) {
                        let rel = u.rel_path.to_string();
                        if let Ok(Some(content)) = read_file(&base.join(&rel)).await {
                            let idx = (u.line_u32() as usize).saturating_sub(1);
                            if let Some(line) = line_at(&content, idx) {
                                row = sqlx::query(
                                    "SELECT done_key, origin, origin_ref, done_tag, done_line, \
                                            target_source_id, done_file \
                                     FROM done_moves \
                                     WHERE username = ? AND target_source_id = ? AND done_file = ? \
                                       AND trim(done_line) = trim(?)",
                                )
                                .bind(username)
                                .bind(source_id)
                                .bind(&rel)
                                .bind(line)
                                .fetch_optional(pool)
                                .await
                                .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
                            }
                        }
                    }
                }
            }
        }
    }
    let Some(row) = row else {
        return Ok(false);
    };

    let stored_key: String = row.try_get("done_key").unwrap_or_default();
    let origin_ref: OriginRef = row
        .try_get::<String, _>("origin_ref")
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or_else(|| ServerFnError::new("Corrupt move record"))?;
    let done_tag: String = row.try_get("done_tag").unwrap_or_default();
    let done_line: String = row.try_get("done_line").unwrap_or_default();
    let target_source_id: i64 = row.try_get("target_source_id").unwrap_or_default();
    let done_file: String = row.try_get("done_file").unwrap_or_default();

    let mut writes: Vec<FileWrite> = Vec::new();
    // A markdown origin is deferred until we know whether it is the same file
    // as the Done file (a task living inside a Done file must be restored and
    // its log line removed in one write, not two).
    let mut markdown_origin: Option<(SourceCfg, String, String)> = None;

    // 1. Restore the origin tag/token.
    match origin_ref.origin.as_str() {
        "markdown" => {
            let (Some(source_id), Some(rel_path)) =
                (origin_ref.source_id, origin_ref.rel_path.clone())
            else {
                return Err(ServerFnError::new("Corrupt markdown move record"));
            };
            let cfg = load_source(pool, username, source_id).await?;
            let base = source_base(&cfg, data_dir)?;
            let content = tokio::fs::read_to_string(base.join(&rel_path))
                .await
                .map_err(|e| ServerFnError::new(format!("Cannot read origin: {e}")))?;
            let new_content = restore_content(&content, &origin_ref);
            markdown_origin = Some((cfg, rel_path, new_content));
        }
        "note" => {
            let note_id = origin_ref
                .note_id
                .ok_or_else(|| ServerFnError::new("Corrupt note move record"))?;
            let text: Option<String> = sqlx::query_scalar("SELECT text FROM notes WHERE id = ?")
                .bind(note_id)
                .fetch_optional(pool)
                .await
                .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
            let text = text.ok_or_else(|| ServerFnError::new("Origin note no longer exists"))?;
            let new_text = restore_content(&text, &origin_ref);
            // Update the body and rebuild its inline-task events in one
            // transaction: without the re-sync the restored token has no
            // `events` row, so its card checkbox can't complete it again.
            let mut tx = pool
                .begin()
                .await
                .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
            let calendar_name: Option<String> =
                sqlx::query_scalar("SELECT calendar_name FROM notes WHERE id = ?")
                    .bind(note_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
            sqlx::query("UPDATE notes SET text = ?, updated_at = datetime('now') WHERE id = ?")
                .bind(&new_text)
                .bind(note_id)
                .execute(&mut *tx)
                .await
                .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
            super::notes::sync_note_tokens(
                &mut tx,
                username,
                note_id,
                calendar_name.as_deref(),
                &new_text,
            )
            .await?;
            tx.commit()
                .await
                .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
        }
        other => return Err(ServerFnError::new(format!("Unknown move origin {other}"))),
    }

    // 2. Remove the Done-file line.
    let target_cfg = load_source(pool, username, target_source_id).await?;
    let target_base = source_base(&target_cfg, data_dir)?;
    let target_content = read_file(&target_base.join(&done_file)).await?;
    let target_after = target_content.as_deref().and_then(|content| {
        remove_line_by_text(content, &done_line)
            .or_else(|| remove_line_containing(content, &done_tag))
    });

    match markdown_origin {
        Some((cfg, rel_path, content)) if cfg.id == target_source_id && rel_path == done_file => {
            // Same file: the restored content already has the active tag back;
            // strip the log line from it and write once.
            let content = remove_line_by_text(&content, &done_line)
                .or_else(|| remove_line_containing(&content, &done_tag))
                .unwrap_or(content);
            writes.push(FileWrite {
                source: cfg,
                rel_path,
                content,
            });
        }
        Some((cfg, rel_path, content)) => {
            writes.push(FileWrite {
                source: cfg,
                rel_path,
                content,
            });
            if let Some(new_content) = target_after {
                writes.push(FileWrite {
                    source: target_cfg,
                    rel_path: done_file,
                    content: new_content,
                });
            }
        }
        None => {
            if let Some(new_content) = target_after {
                writes.push(FileWrite {
                    source: target_cfg,
                    rel_path: done_file,
                    content: new_content,
                });
            }
        }
    }

    // Same file written twice would be two renames; merge identical targets.
    let mut merged: Vec<FileWrite> = Vec::new();
    for w in writes {
        if let Some(existing) = merged
            .iter_mut()
            .find(|e| e.source.id == w.source.id && e.rel_path == w.rel_path)
        {
            existing.content = w.content;
        } else {
            merged.push(w);
        }
    }
    write_files(data_dir, git_pusher, md_trigger, merged).await?;

    // 3. Forget the move + its live done row.
    sqlx::query("DELETE FROM done_moves WHERE username = ? AND done_key = ?")
        .bind(username)
        .bind(&stored_key)
        .execute(pool)
        .await
        .map_err(|e: sqlx::Error| ServerFnError::new(e.to_string()))?;
    let _ = super::done::forget_done_item(pool, username, "markdown", done_key).await;

    Ok(true)
}

/// Forget the move record when a moved item is archived from the Done screen.
pub(crate) async fn forget_move(
    pool: &SqlitePool,
    username: &str,
    done_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM done_moves WHERE username = ? AND done_key = ?")
        .bind(username)
        .bind(done_key)
        .execute(pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_done_paths() {
        assert_eq!(normalize_done_file("Done.md").unwrap(), "Done.md");
        assert_eq!(
            normalize_done_file(" ./archive//Done.md ").unwrap(),
            "archive/Done.md"
        );
        assert_eq!(
            normalize_done_file("archive\\Done.MD").unwrap(),
            "archive/Done.MD"
        );
        assert!(normalize_done_file("").is_err());
        assert!(normalize_done_file("/abs/Done.md").is_err());
        assert!(normalize_done_file("../Done.md").is_err());
        assert!(normalize_done_file("Done.txt").is_err());
    }

    #[test]
    fn builds_a_readable_log_line() {
        assert_eq!(
            done_log_line(
                "- [ ] Buy milk",
                "Buy Milk",
                "#done/2026-12-07/p50/buy-milk"
            ),
            "- [x] Buy milk #done/2026-12-07/p50/buy-milk"
        );
        assert_eq!(
            done_log_line(
                "  * Remember to buy milk  ",
                "Buy Milk",
                "#done/2026-12-07/p50/buy-milk"
            ),
            "- [x] Remember to buy milk #done/2026-12-07/p50/buy-milk"
        );
        assert_eq!(
            done_log_line("", "Buy Milk", "#done/2026-12-07/p50/buy-milk"),
            "- [x] Buy Milk #done/2026-12-07/p50/buy-milk"
        );
        assert_eq!(
            done_log_line("- [ ] ", "", "#done/2026-12-07/p50/buy-milk"),
            "- [x] #done/2026-12-07/p50/buy-milk"
        );
    }

    #[test]
    fn appends_and_reports_the_line_number() {
        assert_eq!(append_line("", "x").0, "x\n");
        assert_eq!(append_line("", "x").1, 1);
        assert_eq!(append_line("a\n", "x").0, "a\nx\n");
        assert_eq!(append_line("a\n", "x").1, 2);
        assert_eq!(append_line("a\n\n", "x").0, "a\n\nx\n");
        assert_eq!(append_line("a\n\n", "x").1, 3);
        assert_eq!(append_line("a", "x").0, "a\nx\n");
        assert_eq!(append_line("a", "x").1, 2);
        assert_eq!(append_line("a\r\n", "x").0, "a\r\nx\r\n");
    }

    #[test]
    fn replaces_or_drops_lines_preserving_crlf() {
        assert_eq!(replace_or_drop_line("a\nb\nc\n", 1, Some("B")), "a\nB\nc\n");
        assert_eq!(replace_or_drop_line("a\nb\nc\n", 1, None), "a\nc\n");
        assert_eq!(
            replace_or_drop_line("a\r\nb\r\n", 0, Some("A")),
            "A\r\nb\r\n"
        );
        assert_eq!(replace_or_drop_line("only", 0, None), "");
    }

    #[test]
    fn finds_restores_and_removes_lines() {
        let content = "# Done\n\n- [x] Old #done/2026-12-01/p5/old\n";
        assert_eq!(find_restore_line(content, 0, ""), Some(1));
        assert_eq!(
            find_restore_line(content, 9, "- [x] Old #done/2026-12-01/p5/old"),
            Some(2)
        );
        assert_eq!(
            insert_tag_on_line("a\n- Buy milk\nc\n", 1, "#task/p5/buy-milk"),
            "a\n- Buy milk #task/p5/buy-milk\nc\n"
        );
        assert_eq!(
            remove_line_by_text(content, "- [x] Old #done/2026-12-01/p5/old").unwrap(),
            "# Done\n\n"
        );
        assert_eq!(
            remove_line_containing(content, "#done/2026-12-01/p5/old").unwrap(),
            "# Done\n\n"
        );
    }

    #[test]
    fn restore_prefers_the_original_line_and_inserts_when_text_changed() {
        let origin = OriginRef {
            origin: "markdown".into(),
            source_id: Some(1),
            rel_path: Some("inbox.md".into()),
            note_id: None,
            line: 2,
            text: "- Buy milk".into(),
            active_tag: "#task/p5/buy-milk".into(),
        };
        // Unchanged: tag goes back onto the same line.
        assert_eq!(
            restore_content("a\n- Buy milk\nc\n", &origin),
            "a\n- Buy milk #task/p5/buy-milk\nc\n"
        );
        // A line was inserted above: follow the text.
        assert_eq!(
            restore_content("new\na\n- Buy milk\nc\n", &origin),
            "new\na\n- Buy milk #task/p5/buy-milk\nc\n"
        );
        // The original line was edited: re-insert the item at its old position.
        assert_eq!(
            restore_content("a\n- Buy oat milk\nc\n", &origin),
            "a\n- Buy milk #task/p5/buy-milk\n- Buy oat milk\nc\n"
        );
        // The file shrank past the original line: append at the end.
        assert_eq!(
            restore_content("a\n", &origin),
            "a\n- Buy milk #task/p5/buy-milk\n"
        );
        // A tag-only origin (empty stripped text) comes back as a tag line.
        let tag_only = OriginRef {
            text: String::new(),
            active_tag: "#await/2026-12-31/renew".into(),
            ..origin
        };
        assert_eq!(
            restore_content("a\nb\n", &tag_only),
            "a\n#await/2026-12-31/renew\nb\n"
        );
    }

    #[test]
    fn origin_ref_round_trips() {
        let r = OriginRef {
            origin: "markdown".into(),
            source_id: Some(3),
            rel_path: Some("inbox.md".into()),
            note_id: None,
            line: 7,
            text: "- Buy milk".into(),
            active_tag: "#task/p5/buy-milk".into(),
        };
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<OriginRef>(&json).unwrap(), r);
    }

    #[test]
    fn detects_effectively_empty_lines() {
        assert!(line_is_effectively_empty(""));
        assert!(line_is_effectively_empty("- [ ] "));
        assert!(line_is_effectively_empty("* [x]"));
        assert!(!line_is_effectively_empty("- [ ] Buy milk"));
    }

    #[test]
    fn log_line_for_await_and_dated_task_shapes() {
        assert_eq!(
            done_log_line(
                "- Renew passport",
                "Renew Passport",
                "#done/2026-12-07/t2025-06-01/renew-passport"
            ),
            "- [x] Renew passport #done/2026-12-07/t2025-06-01/renew-passport"
        );
    }

    #[test]
    fn log_line_does_not_copy_a_second_active_tag() {
        assert_eq!(
            done_log_line_for("- and #task/p2/two", "one", "#done/2026-12-07/p1/one"),
            "- [x] One #done/2026-12-07/p1/one"
        );
        assert_eq!(
            done_log_line_for("- Buy milk", "buy-milk", "#done/2026-12-07/p50/buy-milk"),
            "- [x] Buy milk #done/2026-12-07/p50/buy-milk"
        );
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn noop_pusher() -> GitCommitPusher {
        GitCommitPusher(std::sync::Arc::new(|_id, _paths| {
            Box::pin(async { Ok::<(), String>(()) })
        }))
    }

    fn noop_trigger() -> MarkdownSyncTrigger {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<i64>();
        MarkdownSyncTrigger(tx)
    }

    fn scratch_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tidl-done-move-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn seed_source(pool: &sqlx::SqlitePool, repo: &Path) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO markdown_sources (username, name, type, config) \
             VALUES ('alice', 'Repo', 'filesystem', ?) RETURNING id",
        )
        .bind(serde_json::json!({ "path": repo.to_string_lossy() }).to_string())
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn map_scope(pool: &sqlx::SqlitePool, origin: &str, scope_id: &str, source_id: i64) {
        sqlx::query(
            "INSERT INTO done_scopes \
             (username, origin, scope_id, move_to_source_id, move_to_file) \
             VALUES ('alice', ?, ?, ?, 'Done.md')",
        )
        .bind(origin)
        .bind(scope_id)
        .bind(source_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A completed markdown item is stripped from its source and appended to
    /// Done.md; re-opening restores it and removes the log line (backlog #170).
    #[sqlx::test(migrations = "../../migrations")]
    async fn moves_and_restores_a_markdown_item(pool: sqlx::SqlitePool) {
        let dir = scratch_dir();
        let repo = dir.join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        let inbox = repo.join("inbox.md");
        tokio::fs::write(&inbox, "- [ ] Buy milk #task/p50/buy-milk\n")
            .await
            .unwrap();
        let source_id = seed_source(&pool, &repo).await;
        map_scope(&pool, "markdown", &source_id.to_string(), source_id).await;

        let target = MoveTarget {
            source_id,
            file: "Done.md".into(),
        };
        move_markdown_item(
            &pool,
            "alice",
            &dir,
            &noop_pusher(),
            &noop_trigger(),
            source_id,
            "inbox.md",
            0,
            0,
            &target,
            d(2026, 12, 7),
        )
        .await
        .unwrap();

        assert_eq!(
            tokio::fs::read_to_string(&inbox).await.unwrap(),
            "- [ ] Buy milk\n",
            "only the tag leaves the origin"
        );
        assert_eq!(
            tokio::fs::read_to_string(repo.join("Done.md"))
                .await
                .unwrap(),
            "# Done\n\n- [x] Buy milk #done/2026-12-07/p50/buy-milk\n"
        );
        let (done_key, done_line): (String, String) =
            sqlx::query_as("SELECT done_key, done_line FROM done_moves WHERE username = 'alice'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(done_key, format!("md:{source_id}:Done.md:3:0"));
        assert_eq!(done_line, "- [x] Buy milk #done/2026-12-07/p50/buy-milk");

        let restored = reopen_moved_item(
            &pool,
            "alice",
            &dir,
            &noop_pusher(),
            &noop_trigger(),
            &done_key,
        )
        .await
        .unwrap();
        assert!(restored);
        assert_eq!(
            tokio::fs::read_to_string(&inbox).await.unwrap(),
            "- [ ] Buy milk #task/p50/buy-milk\n"
        );
        assert_eq!(
            tokio::fs::read_to_string(repo.join("Done.md"))
                .await
                .unwrap(),
            "# Done\n\n"
        );
        let moves: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM done_moves WHERE username = 'alice'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(moves, 0);
        tokio::fs::remove_dir_all(&dir).await.ok();
    }

    /// The same flow for a note token: the token leaves the note body and the
    /// readable line lands in the mapped Done file.
    #[sqlx::test(migrations = "../../migrations")]
    async fn moves_and_restores_a_note_item(pool: sqlx::SqlitePool) {
        let dir = scratch_dir();
        let repo = dir.join("repo");
        tokio::fs::create_dir_all(&repo).await.unwrap();
        let source_id = seed_source(&pool, &repo).await;
        sqlx::query(
            "INSERT INTO users (username, email, display_name, password_hash, is_admin) \
             VALUES ('alice', 'alice@example.com', 'alice', 'x', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let collection_id: i64 = sqlx::query_scalar(
            "INSERT INTO note_collections (owner_username, name, color) \
             VALUES ('alice', 'Notes', '#000000') RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        map_scope(&pool, "note", &collection_id.to_string(), source_id).await;
        let note_id: i64 = sqlx::query_scalar(
            "INSERT INTO notes (author_username, collection_id, text) \
             VALUES ('alice', ?, 'Remember #task/p50/buy-milk today') RETURNING id",
        )
        .bind(collection_id)
        .fetch_one(&pool)
        .await
        .unwrap();

        let target = MoveTarget {
            source_id,
            file: "Done.md".into(),
        };
        move_note_item(
            &pool,
            "alice",
            &dir,
            &noop_pusher(),
            &noop_trigger(),
            note_id,
            1,
            0,
            &target,
            d(2026, 12, 7),
        )
        .await
        .unwrap();

        let text: String = sqlx::query_scalar("SELECT text FROM notes WHERE id = ?")
            .bind(note_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(text, "Remember today");
        assert_eq!(
            tokio::fs::read_to_string(repo.join("Done.md"))
                .await
                .unwrap(),
            "# Done\n\n- [x] Remember today #done/2026-12-07/p50/buy-milk\n"
        );

        let done_key: String =
            sqlx::query_scalar("SELECT done_key FROM done_moves WHERE username = 'alice'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(reopen_moved_item(
            &pool,
            "alice",
            &dir,
            &noop_pusher(),
            &noop_trigger(),
            &done_key
        )
        .await
        .unwrap());
        let text: String = sqlx::query_scalar("SELECT text FROM notes WHERE id = ?")
            .bind(note_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(text, "Remember today #task/p50/buy-milk");

        // The restored token must get its mirrored VTODO back, otherwise the
        // note card's checkbox cannot complete it again.
        let (uid, status): (String, String) =
            sqlx::query_as("SELECT uid, status FROM events WHERE source = 'note' AND note_id = ?")
                .bind(note_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(uid, format!("note:{note_id}:1:0"));
        assert_eq!(status, "NEEDS-ACTION");

        assert_eq!(
            tokio::fs::read_to_string(repo.join("Done.md"))
                .await
                .unwrap(),
            "# Done\n\n"
        );
        tokio::fs::remove_dir_all(&dir).await.ok();
    }
}
