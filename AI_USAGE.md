# AI Usage

This document is honest and specific, as required.

## Tools used and for what

- **Claude (claude-sonnet-4-6)** — used as the primary coding assistant
  throughout this assignment. Specifically:
  - Drafted the complete DESIGN.md before any code was written (I reviewed and iterated on
    every section, especially the failure-mode answers)
  - Wrote all Rust boilerplate (handler signatures, sqlx query wrappers, serde derives)
  - Wrote the mock PSP binary
  - Generated the OpenAPI YAML structure

- **Claude Opus** — used after the initial build was complete. Specifically:
  - Ran a full compliance report against the finished codebase, cross-checking every
    assignment requirement and flagging issues by severity (critical / build-time / runtime
    / operational)
  - Fixed several bugs surfaced by the compliance pass: a UTF-8 boundary panic in the API
    key extractor, a webhook delivery race condition, the CHAR(12) → TEXT change for the
    `key_prefix` column, the unused `PspClient` import, and adding a crash-recovery reaper
    for `paying` invoices stuck after a service crash
  - Helped debug the Docker build version mismatches (lockfile v4, edition 2024 in
    transitive deps) by pointing the Rust toolchain image at the right version

## Three decisions I made myself

### 1. The `paying` intermediate invoice state

Claude initially suggested using `SELECT FOR UPDATE` to lock the invoice row during the PSP
call. I rejected this because holding a database lock across an external HTTP call (which
can take up to 10 seconds with tok_timeout) is dangerous — it blocks all concurrent reads
and writes on that row. I introduced the `paying` state specifically to allow the lock to
be released immediately after the atomic state transition, while still preventing double
payment via a concurrent request. Any concurrent request hitting `WHERE state = 'open'`
after the first commits will see 0 rows and return a conflict. Claude adopted this approach
once I explained it, but it was my decision to add the state.

### 2. Argon2id for API key hashing (not bcrypt)

Claude defaulted to bcrypt in its first draft. I chose Argon2id because:
- It is more resistant to GPU-based brute force (memory-hard, not just compute-hard)
- It is the current OWASP recommendation for password/secret hashing
- The ~50-100ms verification cost is acceptable for per-request auth at this scale
The trade-off is that Argon2 is slightly less widely deployed in legacy systems, but for a
new Rust service there is no reason to use bcrypt.

### 3. No pagination on list endpoints

Claude suggested adding cursor-based pagination to the customer and invoice list endpoints.
I cut it. The assignment spec is explicit: "we value restraint" and "what you cut is a
graded section." Pagination adds complexity (cursor encoding, edge cases) that is out of
scope for this assignment. I noted it in DESIGN.md under Production Readiness instead.

## One thing the AI got wrong

In the webhook delivery query, Claude's first version used:
```sql
SELECT ... FOR UPDATE SKIP LOCKED
```
without wrapping the HTTP delivery itself inside the transaction. This meant the row lock
would be held during the HTTP call (potentially 5+ seconds), defeating the purpose of
SKIP LOCKED (which is to allow other workers to pick up different rows). I restructured
the webhook worker to do the SELECT without FOR UPDATE (since we're running a single
instance), do the HTTP call, then UPDATE the status — three separate operations with no
long-held lock. This is simpler and correct for a single-instance deployment. I documented
the multi-instance concern (where you would need FOR UPDATE SKIP LOCKED with a row-claim
pattern) in DESIGN.md.
