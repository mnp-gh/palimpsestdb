# Comment bookkeeping

Status: resolved

Start after v0.4.6 is merged. Go through every comment in `crates/` once and hold it to the rule in `docs/CONVENTIONS.md`: a `//` comment says why, never what the code does. A doc comment says what a reader cannot get from the name and signature.

Found while reviewing v0.4.6, so look for the same elsewhere:

- A doc comment that restates the function's name (`flush_then_trim` had "Flush the engine, then cut the WAL").
- A helper's doc that repeats, nearly word for word, what its caller's doc already says. Keep the contract on the caller and only the reason on the helper.
- Comments that no longer read as sentences after edits.
- Comments made stale by renames or moved code.

## Out of scope

- Doc comments `#![deny(missing_docs)]` requires, and `# Errors` / `# Panics` sections. Shorten them; never remove them.
- Changing code beyond renaming, when a better name makes a comment unnecessary.

## Done when

- Every remaining comment passes the rule above.
- Reviewable: one pull request with a commit per group (the storage crates; the shell and psdb-lint; psdb-core in four), since the whole change is about 75 lines.
