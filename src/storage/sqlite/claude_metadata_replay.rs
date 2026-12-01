//! Repair Claude parser metadata after validating the release's canonical overlap.

use super::*;
use crate::connectors::ExtractedTokenUsage;
use serde_json::{Map, Value};

const FIELDS: [&str; 5] = [
    "message_id",
    "request_id",
    "model",
    "token_usage",
    "tool_call_count",
];

pub(super) struct Revision {
    conversation_id: i64,
    message_id: i64,
    usage: ExtractedTokenUsage,
}

pub(super) fn can_replay(conv: &Conversation) -> bool {
    conv.agent_slug == "claude_code"
        && conv.metadata_json[crate::connectors::claude_code::REPLAY_METADATA_KEY].is_object()
}

fn canonical_overlap_matches(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    messages: &[Message],
) -> Result<bool> {
    // The v0.11.0 parser delivers a whole conversation without prefix receipts.
    // Require coverage of every retained canonical index before changing extras.
    let count = i64::try_from(messages.len())?;
    let outside: Option<i64> = tx
        .query_row_map(
            "SELECT idx FROM messages WHERE conversation_id = ?1
         AND (idx < 0 OR idx >= ?2) LIMIT 1",
            fparams![conversation_id, count],
            |row| row.get_typed(0),
        )
        .optional()?;
    if outside.is_some() {
        return Ok(false);
    }
    for (idx, message) in messages.iter().enumerate() {
        if message.idx != i64::try_from(idx)? {
            return Ok(false);
        }
        let matched: Option<i64> = tx
            .query_row_map(
                "SELECT CASE WHEN (CASE WHEN role = 'assistant' THEN 'agent' ELSE role END) IS ?3
                 AND author IS ?4 AND created_at IS ?5 AND content IS ?6 THEN 1 ELSE 0 END
             FROM messages WHERE conversation_id = ?1 AND idx = ?2",
                fparams![
                    conversation_id,
                    message.idx,
                    role_str(&message.role),
                    message.author.as_deref(),
                    message.created_at,
                    message.content.as_str()
                ],
                |row| row.get_typed(0),
            )
            .optional()?;
        if matched == Some(0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The pinned parser emits raw records for small logs and compact metadata for
/// large ones. Project the raw form onto the same five compact fields.
fn parser_fields(extra: &Value) -> Option<Map<String, Value>> {
    if let Some(cass) = extra.get("cass").and_then(Value::as_object) {
        return Some(cass.clone());
    }
    if extra.as_object().is_some_and(Map::is_empty) {
        return Some(Map::new());
    }
    if !matches!(
        extra.get("type").and_then(Value::as_str),
        Some("assistant" | "user")
    ) {
        return None;
    }

    let mut fields = Map::new();
    for (key, value) in [
        ("message_id", extra.pointer("/message/id")),
        ("request_id", extra.get("requestId")),
        (
            "model",
            extra
                .pointer("/message/model")
                .or_else(|| extra.get("model"))
                .filter(|value| value.as_str().is_some_and(|model| !model.trim().is_empty())),
        ),
    ] {
        if let Some(value) = value.filter(|value| value.is_string()) {
            fields.insert(key.to_owned(), value.clone());
        }
    }

    let usage = crate::connectors::extract_claude_code_tokens(extra);
    let mut tokens = Map::new();
    for (key, value) in [
        ("input_tokens", usage.input_tokens),
        ("output_tokens", usage.output_tokens),
        ("cache_read_tokens", usage.cache_read_tokens),
        ("cache_creation_tokens", usage.cache_creation_tokens),
    ] {
        if let Some(value) = value {
            tokens.insert(key.to_owned(), value.into());
        }
    }
    if let Some(tier) = usage.service_tier.filter(|tier| !tier.trim().is_empty()) {
        tokens.insert("service_tier".into(), tier.into());
    }
    if !tokens.is_empty() {
        tokens.insert("data_source".into(), "api".into());
        fields.insert("token_usage".into(), tokens.into());
    }
    if usage.tool_call_count > 0 {
        fields.insert("tool_call_count".into(), usage.tool_call_count.into());
    }
    Some(fields)
}

pub(super) fn reconcile(
    tx: &FrankenTransaction<'_>,
    conversation_id: i64,
    conv: &Conversation,
    revisions: &mut Vec<Revision>,
) -> Result<()> {
    if !can_replay(conv) {
        return Ok(());
    }
    let Some(external_id) = conv.external_id.as_deref().filter(|id| !id.is_empty()) else {
        return Ok(());
    };
    // Prefix admission permits source-path aliases. Metadata can differ
    // between copies of a transcript, so only the canonical path owns it.
    let same_source: Option<i64> = tx
        .query_row_map(
            "SELECT 1 FROM conversations WHERE id = ?1 AND source_path = ?2
         AND source_id = ?3 AND external_id = ?4
         AND agent_id = (SELECT id FROM agents WHERE slug = 'claude_code')",
            fparams![
                conversation_id,
                conv.source_path.to_string_lossy().as_ref(),
                conv.source_id.as_str(),
                external_id,
            ],
            |row| row.get_typed(0),
        )
        .optional()?;
    if same_source.is_none() || !canonical_overlap_matches(tx, conversation_id, &conv.messages)? {
        return Ok(());
    }

    for message in &conv.messages {
        if !matches!(message.role, MessageRole::Agent | MessageRole::User) {
            continue;
        }
        let Some(fields) = parser_fields(&message.extra_json) else {
            continue;
        };
        // The complete overlap was checked above in this same transaction.
        let row = tx
            .query_row_map(
                "SELECT id, extra_json, extra_bin FROM messages
             WHERE conversation_id = ?1 AND idx = ?2",
                fparams![conversation_id, message.idx],
                |row| {
                    Ok((
                        row.get_typed::<i64>(0)?,
                        row.get_typed::<Option<String>>(1)?,
                        row.get_typed::<Option<Vec<u8>>>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((message_id, json, binary)) = row else {
            continue;
        };
        let binary = binary.as_deref().filter(|bytes| !bytes.is_empty());
        let mut extra: Value = if let Some(bytes) = binary {
            rmp_serde::from_slice(bytes).context("invalid canonical Claude message metadata")?
        } else if let Some(json) = &json {
            serde_json::from_str(json).context("invalid canonical Claude message metadata")?
        } else {
            Value::Null
        };
        if !extra.is_null() && !extra.is_object() {
            continue;
        }
        if extra.get("cass").is_some_and(|cass| !cass.is_object()) {
            continue;
        }
        let previous = extra.get("cass").and_then(Value::as_object);
        let changed = |key| previous.and_then(|cass| cass.get(key)) != fields.get(key);
        if !FIELDS.into_iter().any(changed) {
            continue;
        }
        let analytics_changed = ["model", "token_usage", "tool_call_count"]
            .into_iter()
            .any(changed);
        if extra.is_null() {
            extra = Value::Object(Map::new());
        }
        let top = extra
            .as_object_mut()
            .expect("validated Claude metadata object");
        let cass = top
            .entry("cass")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .expect("validated Claude CASS metadata object");
        for key in FIELDS {
            if let Some(value) = fields.get(key) {
                cass.insert(key.to_owned(), value.clone());
            } else {
                cass.remove(key);
            }
        }
        if cass.is_empty() {
            top.remove("cass");
        }
        // Keep the original encoding and leave the inactive column alone.
        if binary.is_none() && json.is_some() {
            let encoded = serde_json::to_string(&extra)?;
            tx.execute_compat(
                "UPDATE messages SET extra_json = ?2 WHERE id = ?1",
                fparams![message_id, encoded.as_str()],
            )?;
        } else {
            let encoded = rmp_serde::to_vec(&extra)?;
            tx.execute_compat(
                "UPDATE messages SET extra_bin = ?2 WHERE id = ?1",
                fparams![message_id, encoded.as_slice()],
            )?;
        }
        if analytics_changed {
            revisions.push(Revision {
                conversation_id,
                message_id,
                usage: crate::connectors::extract_tokens_for_agent(
                    "claude_code",
                    &extra,
                    &message.content,
                    role_as_str(&message.role),
                ),
            });
        }
    }
    Ok(())
}

pub(super) fn apply_analytics(
    tx: &FrankenTransaction<'_>,
    pricing: &PricingTable,
    revisions: Vec<Revision>,
) -> Result<bool> {
    let mut summarized = HashMap::new();
    for revision in revisions {
        let usage = &revision.usage;
        let model = usage
            .model_name
            .as_deref()
            .map(crate::connectors::normalize_model);
        let family = model
            .as_ref()
            .map_or("unknown", |model| model.family.as_str());
        let tier = model
            .as_ref()
            .map_or("unknown", |model| model.tier.as_str());
        let provider = usage
            .provider
            .as_deref()
            .or_else(|| model.as_ref().map(|model| model.provider.as_str()))
            .unwrap_or("unknown");
        let message_id = revision.message_id;
        if let Some(old) = franken_message_revision_metrics(tx, message_id)? {
            let mut new = old.clone();
            new.model_name.clone_from(&usage.model_name);
            new.model_family = family.into();
            new.model_tier = tier.into();
            new.provider = provider.into();
            new.api_input_tokens = usage.input_tokens;
            new.api_output_tokens = usage.output_tokens;
            new.api_cache_read_tokens = usage.cache_read_tokens;
            new.api_cache_creation_tokens = usage.cache_creation_tokens;
            new.api_thinking_tokens = usage.thinking_tokens;
            new.api_service_tier.clone_from(&usage.service_tier);
            new.api_data_source = usage.data_source.as_str().into();
            new.tool_call_count = i64::from(usage.tool_call_count);
            new.has_tool_calls = usage.has_tool_calls;
            franken_replace_revision_rollup_contribution(tx, &old, &new)?;
            tx.execute_compat(
                "UPDATE message_metrics SET model_name = ?2, model_family = ?3,
                 model_tier = ?4, provider = ?5, api_input_tokens = ?6, api_output_tokens = ?7,
                 api_cache_read_tokens = ?8, api_cache_creation_tokens = ?9,
                 api_thinking_tokens = ?10, api_service_tier = ?11, api_data_source = ?12,
                 tool_call_count = ?13, has_tool_calls = ?14 WHERE message_id = ?1",
                fparams![
                    message_id,
                    new.model_name.as_deref(),
                    family,
                    tier,
                    provider,
                    new.api_input_tokens,
                    new.api_output_tokens,
                    new.api_cache_read_tokens,
                    new.api_cache_creation_tokens,
                    new.api_thinking_tokens,
                    new.api_service_tier.as_deref(),
                    new.api_data_source.as_str(),
                    new.tool_call_count,
                    i64::from(new.has_tool_calls)
                ],
            )?;
        }

        // Track B has a separate ledger. Track A may have been backfilled on
        // its own, so build deltas only for rows present in this ledger.
        let ledger = tx.query_params(
            "SELECT day_id, source_id, COALESCE(model_family, 'unknown'), role, content_chars,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    thinking_tokens, tool_call_count, estimated_cost_usd
             FROM token_usage WHERE message_id = ?1",
            fparams![message_id],
        )?;
        let Some(old) = ledger.first() else {
            continue;
        };
        let day: i64 = old.get_typed(0)?;
        let source: String = old.get_typed(1)?;
        let old_family: String = old.get_typed(2)?;
        let role: String = old.get_typed(3)?;
        let chars: i64 = old.get_typed(4)?;
        let old_usage = ExtractedTokenUsage {
            input_tokens: old.get_typed(5)?,
            output_tokens: old.get_typed(6)?,
            cache_read_tokens: old.get_typed(7)?,
            cache_creation_tokens: old.get_typed(8)?,
            thinking_tokens: old.get_typed(9)?,
            tool_call_count: u32::try_from(old.get_typed::<i64>(10)?)?,
            ..ExtractedTokenUsage::default()
        };
        let old_cost = old.get_typed::<Option<f64>>(11)?.unwrap_or(0.0);
        let cost = pricing.compute_cost(
            usage.model_name.as_deref(),
            day,
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens,
        );
        let conversation_id = revision.conversation_id;
        let previous_session_family = summarized.entry(conversation_id).or_insert(None);
        if old_family != family && previous_session_family.is_none() {
            *previous_session_family = Some(session_family(tx, conversation_id)?);
        }
        let mut previous = TokenStatsAggregator::new();
        previous.record(
            "claude_code",
            &source,
            day,
            &old_family,
            &role,
            &old_usage,
            chars,
            old_cost,
        );
        let mut current = TokenStatsAggregator::new();
        current.record(
            "claude_code",
            &source,
            day,
            family,
            &role,
            usage,
            chars,
            cost.unwrap_or(0.0),
        );
        replace_token_stats(tx, previous, current, family)?;

        tx.execute_compat(
            "UPDATE token_usage SET model_name = ?2, model_family = ?3, model_tier = ?4,
             provider = ?5, input_tokens = ?6, output_tokens = ?7, cache_read_tokens = ?8,
             cache_creation_tokens = ?9, thinking_tokens = ?10, total_tokens = ?11,
             service_tier = ?12, data_source = ?13, estimated_cost_usd = ?14,
             tool_call_count = ?15, has_tool_calls = ?16 WHERE message_id = ?1",
            fparams![
                message_id,
                usage.model_name.as_deref(),
                family,
                tier,
                provider,
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens,
                usage.thinking_tokens,
                usage.total_tokens(),
                usage.service_tier.as_deref(),
                usage.data_source.as_str(),
                cost,
                i64::from(usage.tool_call_count),
                i64::from(usage.has_tool_calls)
            ],
        )?;
    }
    for (&conversation_id, old_family) in &summarized {
        if let Some(old_family) = old_family {
            let family = session_family(tx, conversation_id)?;
            if *old_family != family {
                let (started_at, source): (Option<i64>, String) = tx.query_row_map(
                    "SELECT started_at, source_id FROM conversations WHERE id = ?1",
                    fparams![conversation_id],
                    |row| Ok((row.get_typed(0)?, row.get_typed(1)?)),
                )?;
                let day = started_at
                    .map(FrankenStorage::day_id_from_millis)
                    .unwrap_or(0);
                let mut previous = TokenStatsAggregator::new();
                previous.record_session("claude_code", &source, day, old_family);
                let mut current = TokenStatsAggregator::new();
                current.record_session("claude_code", &source, day, &family);
                replace_token_stats(tx, previous, current, &family)?;
            }
        }
        franken_update_conversation_token_summaries_in_tx(tx, conversation_id)?;
    }
    Ok(!summarized.is_empty())
}

// The Track B rebuild attributes a session to the last known ledger model.
fn session_family(tx: &FrankenTransaction<'_>, conversation_id: i64) -> Result<String> {
    Ok(tx
        .query_row_map(
            "SELECT model_family FROM token_usage
         WHERE conversation_id = ?1 AND model_family <> 'unknown' ORDER BY id DESC LIMIT 1",
            fparams![conversation_id],
            |row| row.get_typed::<String>(0),
        )
        .optional()?
        .unwrap_or_else(|| "unknown".into()))
}

fn replace_token_stats(
    tx: &FrankenTransaction<'_>,
    previous: TokenStatsAggregator,
    current: TokenStatsAggregator,
    new_family: &str,
) -> Result<()> {
    let current = current.expand();
    let mut changes = Vec::new();
    for (day, agent, source, family, old) in previous.expand() {
        // A ledger row can outlive a deferred or unbuilt daily aggregate.
        // A destination bucket is created only when its old contribution
        // was present. The same check also avoids negative session counts.
        let present: Option<i64> = tx.query_row_map(
            "SELECT 1 FROM token_daily_stats WHERE day_id = ?1 AND agent_slug = ?2
             AND source_id = ?3 AND model_family = ?4 AND api_call_count >= ?5 AND session_count >= ?6",
            fparams![day, agent.as_str(), source.as_str(), family.as_str(), old.api_call_count, old.session_count],
            |row| row.get_typed(0),
        ).optional()?;
        if present.is_none() {
            continue;
        }
        let target = if family == "all" { "all" } else { new_family };
        let replacement = current
            .iter()
            .find(|(d, a, s, m, _)| *d == day && *a == agent && *s == source && m == target)
            .context("missing replacement Claude token bucket")?;
        changes.push((
            day,
            agent,
            source,
            family,
            TokenStatsDelta {
                api_call_count: -old.api_call_count,
                user_message_count: -old.user_message_count,
                assistant_message_count: -old.assistant_message_count,
                tool_message_count: -old.tool_message_count,
                total_input_tokens: -old.total_input_tokens,
                total_output_tokens: -old.total_output_tokens,
                total_cache_read_tokens: -old.total_cache_read_tokens,
                total_cache_creation_tokens: -old.total_cache_creation_tokens,
                total_thinking_tokens: -old.total_thinking_tokens,
                grand_total_tokens: -old.grand_total_tokens,
                total_content_chars: -old.total_content_chars,
                total_tool_calls: -old.total_tool_calls,
                estimated_cost_usd: -old.estimated_cost_usd,
                session_count: -old.session_count,
            },
        ));
        changes.push(replacement.clone());
    }
    franken_update_token_daily_stats_batched_in_tx(tx, &changes)?;
    Ok(())
}
