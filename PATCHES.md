# CASS deploy patches

The deploy stack starts at upstream v0.11.0 (`56a3cd4e`). The release candidate builds on the existing `ome/deploy` baseline (`5d2fc9bc`).

| Published fork fix | Release disposition |
| --- | --- |
| Cline and Cursor SSH discovery (`ab1f1dfa`) | Runtime diff already carried by `b8772094`. The synthetic fixture on the fix branch uses a newer timestamp. |
| Hermes mirror routing (`dc31d8a1`) | Already carried by `0521324a`. The mirror routes to Hermes and Shelley requires its three-table signature. |
| Hermes repeated occurrences (`13ebc181`) | Counters and indices remain occurrence-based through the guards in `0521324a`. Ported the three-route regression. |
| OpenCode v2 replay (`6035c61e`) | Ported metadata enrichment by unique native message identity and exact canonical row match. |
| Codex late usage (`88e6d1f5`) | Tightened the replay in `0521324a` with exact provenance and occurrence checks, envelope preservation, and token-ledger generation tracking. |
| Claude metadata replay (`401db73a`) | Ported the five parser fields and transactional analytics using stable whole-transcript evidence and complete canonical overlap on this release. |
| Provider title refresh (`c9302352`) | Kept database-title inference for OpenCode and Hermes from `908ac720`. Added Codex title index observation and watch routing, native Claude session ownership, and title-only checkpoint accounting. |

The one-time exact-path stale-index cleanup used a separate maintenance executable. Upstream now has batch exact-source selection and bounded deletion and repair commits. This feature has no runtime overlay on the current deploy branch.
