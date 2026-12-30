# Plans

Work that has been designed or proposed but not built. Nothing here describes how r7 behaves.
When a plan ships, its durable parts move into a design doc one level up, and the plan itself
moves to [`../history/`](../history/).

Every plan is weighed against the product focus set on 2026-10-02: **the audit journal, clean
configuration, and fixed, predictable routing. No scripting.** A plan that does not serve one of
these stays parked.

| Plan | State | Notes |
|---|---|---|
| Live-tailing doorbell (step 4 of [`../history/live-tailing.md`](../history/live-tailing.md)) | Parked | Only worth building if a real consumer needs sub-millisecond latency when idle. |
| Fewer journal invariants ("How to get to two" in [`../history/journal-invariants.md`](../history/journal-invariants.md)) | Target | No owner. |
| ASVS gaps and roadmap: bcrypt cost floor, SBOM, base image scanning | To do | Tracked in [`../asvs-l2.md`](../asvs-l2.md), "Gaps". |
| ClickHouse index and MCP server over WARC files | Out of scope | [`../warc.md`](../warc.md) "Scope": glue for users to write, not part of r7. |
