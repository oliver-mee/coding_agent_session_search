//! Scoped title authority; display titles inferred from messages are not edits.
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{NormalizedConversation, parse_timestamp};

pub(crate) const REVISION_KEY: &str = "native_title_revision";

type Titles = HashMap<String, (i64, String)>;
type TitleIndex = (PathBuf, SystemTime, u64, Titles);
thread_local! {
    static CODEX_TITLES: RefCell<Option<TitleIndex>> = const { RefCell::new(None) };
}

fn millis(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis()
        .try_into()
        .ok()
}

fn file_revision(path: &Path) -> Option<i64> {
    millis(path.metadata().ok()?.modified().ok()?)
}

fn jsonl(file: File) -> impl Iterator<Item = serde_json::Value> {
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str(&line).ok())
}

fn claude(conv: &NormalizedConversation) -> Option<(i64, String)> {
    let path = &conv.source_path;
    if path.extension()?.to_str()? != "jsonl" {
        return None;
    }
    let id = conv.metadata.get("sessionId")?.as_str()?;
    let revision = file_revision(path)?;
    let mut custom = None;
    let mut generated = None;
    for record in jsonl(File::open(path).ok()?) {
        let record_id = record.get("sessionId").and_then(serde_json::Value::as_str);
        match record.get("type").and_then(serde_json::Value::as_str) {
            Some("custom-title") if record_id == Some(id) => {
                if let Some(title) = nonblank(record.get("customTitle")) {
                    custom = Some(title.to_owned());
                }
            }
            Some("ai-title") if record_id.is_none() || record_id == Some(id) => {
                if let Some(title) =
                    nonblank(record.get("aiTitle")).or_else(|| nonblank(record.get("title")))
                {
                    generated = Some(title.to_owned());
                }
            }
            _ => {}
        }
    }
    (file_revision(path)? == revision).then_some(())?;
    // A generated title appearing later must never take precedence over /rename.
    let authority = i64::from(custom.is_some());
    Some((encode_revision(authority, revision)?, custom.or(generated)?))
}

fn nonblank(value: Option<&serde_json::Value>) -> Option<&str> {
    value?.as_str().filter(|title| !title.trim().is_empty())
}

fn encode_revision(authority: i64, revision: i64) -> Option<i64> {
    // Leave ample room for millisecond revisions (through year 30,000+).
    const RANGE: i64 = 1_000_000_000_000_000;
    (0..RANGE)
        .contains(&revision)
        .then_some(authority * RANGE + revision)
}

fn index_stamp(metadata: Metadata) -> Option<(SystemTime, u64)> {
    Some((metadata.modified().ok()?, metadata.len()))
}

pub(crate) fn codex_index_path(path: &Path) -> Option<PathBuf> {
    let root = path.ancestors().skip(1).find(|ancestor| {
        matches!(
            ancestor.file_name().and_then(|s| s.to_str()),
            Some("sessions" | "archived_sessions")
        )
    })?;
    Some(root.parent()?.join("session_index.jsonl"))
}

fn codex(path: &Path) -> Option<(i64, String)> {
    let name = path.file_name()?.to_str()?;
    // A canonical rollout filename ends in the native UUID, whereas the CASS
    // external ID is deliberately a scoped relative path.
    let stem = name.strip_prefix("rollout-")?.split('.').next()?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    if !id.bytes().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    }) {
        return None;
    }
    let index = codex_index_path(path)?;
    let (modified, len) = index_stamp(index.metadata().ok()?)?;
    CODEX_TITLES.with_borrow_mut(|cached| {
        if !cached
            .as_ref()
            .is_some_and(|(path, ts, size, _)| *path == index && *ts == modified && *size == len)
        {
            let mut titles: Titles = HashMap::new();
            for entry in jsonl(File::open(&index).ok()?) {
                let (Some(id), Some(title), Some(ts)) = (
                    entry.get("id").and_then(serde_json::Value::as_str),
                    nonblank(entry.get("thread_name")),
                    entry.get("updated_at").and_then(parse_timestamp),
                ) else {
                    continue;
                };
                if titles.get(id).is_none_or(|(old, _)| ts >= *old) {
                    titles.insert(id.to_owned(), (ts, title.to_owned()));
                }
            }
            (index_stamp(index.metadata().ok()?)? == (modified, len)).then_some(())?;
            *cached = Some((index, modified, len, titles));
        }
        cached.as_ref()?.3.get(id).cloned()
    })
}

fn database_title(conv: &NormalizedConversation) -> Option<(i64, String)> {
    let title = conv
        .title
        .as_ref()
        .filter(|title| !title.trim().is_empty())?;
    // Mirror the pinned providers' exact fallback rules. If a native title
    // happens to equal the fallback, its authority cannot be proved here.
    let fallback = conv
        .messages
        .first()
        .filter(|msg| conv.agent_slug != "hermes" || msg.role == "user")
        .and_then(|msg| msg.content.lines().next())
        .map(|line| line.chars().take(100).collect::<String>());
    if fallback.as_ref() == Some(title) {
        return None;
    }
    let revision = if conv.agent_slug == "opencode" {
        // The connector prefers the native session update time, independent
        // of the time of the last message. Require a known timestamp.
        conv.ended_at?
    } else {
        // Hermes has no per-title clock. Use the physical store revision,
        // including a title-only transaction that is still in the WAL.
        let db = conv.source_path.parent()?;
        (db.file_name()?.to_str()? == "state.db").then_some(())?;
        let mut wal = db.as_os_str().to_owned();
        wal.push("-wal");
        file_revision(db)?.max(file_revision(Path::new(&wal)).unwrap_or(0))
    };
    Some((revision, title.clone()))
}

pub(crate) fn enrich(conv: &mut NormalizedConversation) {
    let title = match conv.agent_slug.as_str() {
        "claude_code" => claude(conv),
        "codex" => codex(&conv.source_path),
        "opencode" | "hermes" => database_title(conv),
        _ => return,
    };
    if let Some((revision, title)) = title
        && let Some(metadata) = conv.metadata.as_object_mut()
    {
        metadata.insert(REVISION_KEY.into(), revision.into());
        conv.title = Some(title);
    }
}
