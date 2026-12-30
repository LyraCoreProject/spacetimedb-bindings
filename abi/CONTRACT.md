# Native rules ABI 2

The trusted local cdylib exports `lyracore_rules` as `Entry`. It returns the address
of the header of one immutable static `Rules`. Check all three fields against
`HEADER` before casting. Change VERSION for any layout, signature or semantic change.
Both builds pin this crate, use the same little-endian target and unwind on panic.

## Lifetime

Only the function table and opaque world handle survive a call. Keep the image
mapped through writer exit and TLS destruction. The library allocates a fresh world
in `open`, writes a non-null handle on success only and frees it in `close`.
One serial writer owns it per Shard generation. Never move, reenter or share a world.
Different writers may enter the same image concurrently. No mutable global world.

Pass valid, aligned slices even at length zero. The caller owns out parameters and
reads them only on success. Every argument, callback, context and buffer is borrowed
until its immediate invocation returns. Only copy from a sink or row visitor.
Never reenter a store from its visitor. No Rust layout, destructor, allocator or
unwind crosses this boundary. Catch panics inside each entry and callback, return
PANIC and propagate failed callbacks. The Host remembers callback failures even
if ignored, except recoverable UNIQUE and MISSING. An edit gives OVERFLOW
if a home cannot keep the id of the row. FAILURE covers all other faults.

## Registry and tables

`describe` writes one BSATN RawModuleDef::V10. The registry dispatches by zero-based
reducer ID in that definition. At open copy the engine IDs by stored table and
index name. Bind sequences by table ID and column ordinal on the Host. Use these
IDs on both sides throughout the generation. Event tables and stored names starting
with `volatile_` belong to the live store. Keep their engine definitions empty.

`call` gets BSATN arguments, connection (zero if absent), UTF-8 JWT claims (empty
if absent) and Host callbacks. Time is Unix microseconds, identities and connection
are little-endian, log uses SpacetimeDB levels and UTF-8. Write at most one result
to the sink, BSATN on OK (omit for void), exact UTF-8 on USER (reducer Err).

Host scan/edit/count take the call context for saved rows. Rules equivalents take
the world for live rows. ALL ignores index. POINT uses a complete BSATN key.
RANGE uses a BSATN prefix of prefix_len columns and two BSATN bounds as in
index_scan_range. Rows get BSATN with empty offsets, or if page=1 may get the
borrowed fixed row page bytes and one byte offset per column. Read only declared
fixed primitive fields, unaligned. Copy before returning. No page pointers escape.

INSERT and UPDATE take one BSATN row, UPDATE by unique index. Write generated
column values concatenated in engine order to the sink, once even if empty.
DELETE matches a whole row, DELETE_SCAN matches a scan, CLEAR takes only table.
The out count is rows deleted or cleared, zero for INSERT/UPDATE. Sequence returns
the next engine i128 little-endian for a live column. Gaps survive rollback.
On a live table the Host uses only INSERT and DELETE. After another edit of the
same call, CLEAR and UPDATE can give another count or error for a table with a home.

## One transaction

1. Start or adopt a serializable MutTx. The first call or live edit starts undo
   before mutation. Read through that MutTx and the same live world. Run disconnect
   bookkeeping and success hooks. Prepare once. The live store names each table
   with net changes and their number, or with zeros if it did not count them. If
   the Host answers that something reads this table, the store then emits its
   (table, kind, BSATN row): net REMOVED and ADDED rows, or each EVENT in insertion
   order. The Host copies, validates and stages them for subscriptions and timers
   before commit.
2. Hold the subscription lock across commit_tx_downgrade. This is the only commit.
   Immediately finish under the downgraded lock, dropping undo without allocation
   or fallible work. Deliver combined deltas and arm timers only after success.
   Never log live deltas. Never undo or retry an uncertain or committed call.
3. On any earlier failure roll back MutTx, undo the world once (safe if idle),
   discard all staged output and report failure. Fence on panic, uncertain commit
   or failed finish/undo. Reopen before serving again. Close only an idle or
   fenced world on its writer.

## Development reload

The optional C export `lyracore_import_v1(Handle, u32, Bytes, Slice<usize>) -> Status`
imports one live table into a fresh world. It takes the candidate's table ID,
concatenated BSATN rows and their cumulative end offsets in the previous scan order.
The Host appends any column defaults before import. Rebuild indexes, preserve row
order and skip sequences, undo, events, deltas and scheduling. A home may give the
rows in another order, and the Host compares them without it. No saved rows cross
this interface. Discard the candidate on failure. The normal `Rules` layout and
entry points stay unchanged.
