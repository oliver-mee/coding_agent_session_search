use super::*;
use crate::connectors::{Connector, ScanContext, ScanRoot};
use serde_json::json;
use tempfile::TempDir;

struct ReplayFixture {
    _dir: TempDir,
    source: PathBuf,
    storage: FrankenStorage,
    agent: i64,
}

impl ReplayFixture {
    fn new(provider: &str) -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let storage = FrankenStorage::open(&dir.path().join("archive.db"))?;
        let agent = storage.ensure_agent(&Agent {
            id: None,
            slug: provider.into(),
            name: provider.into(),
            version: None,
            kind: AgentKind::Cli,
        })?;
        let source = dir.path().join("rollout-replay.jsonl");
        Ok(Self {
            _dir: dir,
            source,
            storage,
            agent,
        })
    }

    fn scan(&self, connector: &dyn Connector) -> Result<Conversation> {
        let ctx = ScanContext::with_roots(
            self._dir.path().join("cass"),
            vec![ScanRoot::local(self.source.clone())],
            None,
        );
        let mut conversations = connector.scan(&ctx)?;
        assert_eq!(conversations.len(), 1);
        Ok(crate::indexer::persist::map_to_internal(
            &conversations.remove(0),
        ))
    }

    fn batch(&self, conv: &Conversation, deferred: bool) -> Result<InsertOutcome> {
        self.storage
            .insert_conversations_batched_with_analytics(&[(self.agent, None, conv)], deferred)?
            .pop()
            .context("missing replay outcome")
    }

    fn direct(&self, conv: &Conversation) -> Result<InsertOutcome> {
        self.storage
            .insert_conversation_tree_with_analytics(self.agent, None, conv, false)
    }

    fn scalar(&self, sql: &str) -> Result<i64> {
        Ok(self
            .storage
            .raw()
            .query_row_map(sql, fparams![], |row| row.get_typed(0))?)
    }

    fn assert_no_semantic_revision(&self) -> Result<()> {
        for tier in [SemanticIdentityTier::Fast, SemanticIdentityTier::Quality] {
            assert_eq!(
                self.storage.semantic_identity_rebuild_generation(tier)?,
                None
            );
        }
        Ok(())
    }
}

#[test]
fn release_claude_replay_checks_overlap_and_updates_materialized_analytics() -> Result<()> {
    for deferred in [false, true] {
        let fixture = ReplayFixture::new("claude_code")?;
        let reply = json!({
            "type": "assistant", "uuid": "reply", "requestId": "request", "sessionId": "session",
            "timestamp": "2026-11-23T12:00:00Z",
            "message": {
                "id": "message", "role": "assistant", "model": "claude-opus-4-6",
                "content": [
                    {"type": "text", "text": "reply text"},
                    {"type": "tool_use", "id": "tool", "name": "example", "input": {}}
                ],
                "usage": {"input_tokens": 100, "output_tokens": 30, "cache_read_input_tokens": 20}
            }
        });
        let user = json!({
            "type": "user", "uuid": "prompt", "sessionId": "session",
            "timestamp": "2026-11-23T12:00:01Z",
            "message": {"role": "user", "content": "prompt text"}
        });
        std::fs::write(&fixture.source, format!("{reply}\n{user}\n"))?;
        let mut incoming =
            fixture.scan(&crate::connectors::claude_code::ClaudeCodeConnector::new())?;
        assert!(claude_metadata_replay::can_replay(&incoming));
        assert_eq!(incoming.messages.len(), 2);
        let mut legacy = incoming.clone();
        legacy
            .metadata_json
            .as_object_mut()
            .unwrap()
            .remove(crate::connectors::claude_code::REPLAY_METADATA_KEY);
        legacy.messages[0].extra_json = json!({
            "custom": {"keep": [1, 2]},
            "cass": {"message_id": "stale", "model": "gpt-5", "tool_call_count": 3,
                "attachments": ["keep"]}
        });
        let id = fixture.batch(&legacy, deferred)?.conversation_id;
        let before = serde_json::to_value(fixture.storage.fetch_messages(id)?)?;
        let mut mismatch = incoming.clone();
        mismatch.messages[1].created_at = None;
        assert!(fixture.batch(&mismatch, true)?.updated_indices.is_empty());
        assert_eq!(
            serde_json::to_value(fixture.storage.fetch_messages(id)?)?,
            before
        );
        let mut alias = incoming.clone();
        alias.source_path.set_file_name("alias.jsonl");
        assert_eq!(fixture.direct(&alias)?.conversation_id, id);
        assert_eq!(
            serde_json::to_value(fixture.storage.fetch_messages(id)?)?,
            before
        );
        if deferred {
            // Exercise the large-transcript projection independently of raw JSON.
            incoming.messages[0].extra_json = json!({"cass": {
                "message_id": "message", "request_id": "request", "model": "claude-opus-4-6",
                "tool_call_count": 1, "token_usage": {"input_tokens": 100, "output_tokens": 30,
                    "cache_read_tokens": 20, "data_source": "api"}
            }});
        }
        let expected = json!({
            "message_id": "message", "request_id": "request", "model": "claude-opus-4-6",
            "tool_call_count": 1, "token_usage": {"input_tokens": 100, "output_tokens": 30,
                "cache_read_tokens": 20, "data_source": "api"}, "attachments": ["keep"]
        });
        for direct in [false, true] {
            let outcome = if direct {
                fixture.direct(&incoming)?
            } else {
                fixture.batch(&incoming, true)?
            };
            assert!(outcome.inserted_indices.is_empty());
            assert!(outcome.updated_indices.is_empty());
            let mut rows = serde_json::to_value(fixture.storage.fetch_messages(id)?)?;
            assert_eq!(rows[0]["extra_json"]["cass"], expected);
            rows[0]["extra_json"]["cass"] = before[0]["extra_json"]["cass"].clone();
            assert_eq!(rows, before);
            fixture.assert_no_semantic_revision()?;
            let expected_input = if deferred { 0 } else { 100 };
            for sql in [
                "SELECT COALESCE(SUM(api_input_tokens),0) FROM message_metrics WHERE api_data_source = 'api'",
                "SELECT COALESCE(SUM(input_tokens),0) FROM token_usage WHERE data_source = 'api'",
                "SELECT COALESCE(SUM(api_input_tokens_total),0) FROM usage_daily",
                "SELECT COALESCE(SUM(api_input_tokens_total),0) FROM usage_models_daily WHERE model_family = 'claude'",
                "SELECT COALESCE(SUM(total_input_tokens),0) FROM token_daily_stats WHERE agent_slug = 'claude_code' AND source_id = 'local' AND model_family = 'claude'",
            ] {
                assert_eq!(fixture.scalar(sql)?, expected_input, "{sql}");
            }
            if deferred {
                for table in [
                    "token_usage",
                    "message_metrics",
                    "usage_daily",
                    "token_daily_stats",
                ] {
                    assert_eq!(
                        fixture.scalar(&format!("SELECT COUNT(*) FROM {table}"))?,
                        0,
                        "{table}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn release_codex_replay_keeps_projections_and_corrects_the_existing_ledger() -> Result<()> {
    let fixture = ReplayFixture::new("codex")?;
    let reply = r#"{"timestamp":"2026-11-23T12:00:00Z","type":"response_item","model":"gpt-5","payload":{"role":"assistant","content":"Reply text"}}"#;
    let usage = r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":40,"output_tokens":12}}}}"#;
    std::fs::write(&fixture.source, format!("{reply}\n{usage}\n"))?;
    let incoming = fixture.scan(&crate::connectors::codex::CodexConnector::new())?;
    assert_eq!(incoming.messages.len(), 1);
    assert_eq!(
        incoming.messages[0].extra_json["cass"]["token_usage"]["input_tokens"],
        40
    );
    let mut legacy = incoming.clone();
    legacy.messages[0].extra_json["cass"]["token_usage"]["input_tokens"] = 10.into();
    let id = fixture.batch(&legacy, false)?.conversation_id;
    let before = serde_json::to_value(fixture.storage.fetch_messages(id)?)?;
    let initial_generation =
        token_daily_stats_ledger_fingerprint(fixture.storage.raw())?.fingerprint();
    let mut mismatch = incoming.clone();
    mismatch.messages[0].author = Some("different author".into());
    fixture.batch(&mismatch, true)?;
    assert_eq!(
        serde_json::to_value(fixture.storage.fetch_messages(id)?)?,
        before
    );
    let mut alias = incoming.clone();
    alias.source_path.set_file_name("alias.jsonl");
    assert_eq!(fixture.direct(&alias)?.conversation_id, id);
    assert_eq!(
        serde_json::to_value(fixture.storage.fetch_messages(id)?)?,
        before
    );
    let outcome = fixture.batch(&incoming, true)?;
    assert!(outcome.inserted_indices.is_empty());
    assert!(outcome.updated_indices.is_empty());
    let mut expected = before;
    expected[0]["extra_json"]["cass"]["token_usage"] =
        incoming.messages[0].extra_json["cass"]["token_usage"].clone();
    assert_eq!(
        serde_json::to_value(fixture.storage.fetch_messages(id)?)?,
        expected
    );
    let repaired_generation =
        token_daily_stats_ledger_fingerprint(fixture.storage.raw())?.fingerprint();
    assert_ne!(repaired_generation, initial_generation);
    assert!(fixture.direct(&incoming)?.updated_indices.is_empty());
    assert_eq!(
        token_daily_stats_ledger_fingerprint(fixture.storage.raw())?.fingerprint(),
        repaired_generation
    );
    for sql in [
        "SELECT SUM(api_input_tokens) FROM message_metrics WHERE api_data_source = 'api'",
        "SELECT SUM(input_tokens) FROM token_usage WHERE data_source = 'api'",
        "SELECT SUM(api_input_tokens_total) FROM usage_models_daily",
        "SELECT total_input_tokens FROM conversations",
        "SELECT total_input_tokens FROM token_daily_stats WHERE agent_slug = 'all' AND source_id = 'all' AND model_family = 'all'",
    ] {
        assert_eq!(fixture.scalar(sql)?, 40, "{sql}");
    }
    fixture.assert_no_semantic_revision()?;
    Ok(())
}
