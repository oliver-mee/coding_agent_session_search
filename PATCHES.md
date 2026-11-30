# CASS deploy patches

The deploy branch tracks the v0.11.0 release plus the following changes. Upstream fix branches start at upstream main.

| Patch | Reason | Upstream status |
| --- | --- | --- |
| Provider title refresh | Refresh existing Codex and Claude titles from authoritative provider metadata. | Separate proposal in preparation |
| Cline and Cursor SSH discovery | Discover provider data under native mirror buckets. | [Draft #576](https://github.com/Dicklesworthstone/coding_agent_session_search/pull/576) |
| Hermes mirror routing | Route Hermes mirrors correctly and require SQLite schema evidence for Shelley. | Separate proposal in preparation |
| Hermes repeated occurrences | Preserve repeated messages at distinct positions during ingestion. | Separate proposal in preparation |
| Codex late usage | Reconcile API usage and derived analytics on matching existing messages. | Separate proposal in preparation |

The one-time exact-path stale-index cleanup used a separate maintenance executable. Upstream now has batch exact-source selection and bounded deletion and repair commits. This feature has no runtime overlay on the current deploy branch.
