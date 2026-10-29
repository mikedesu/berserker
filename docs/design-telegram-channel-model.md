# Design note — Telegram channel model (cursor reads, broadcast, multi-channel)

> **Status: DEFERRED (operator decision, 2026-10-28).** Parked behind Phase 6 (the
> v1.0 ship line). Pull into its own plan-first slice when the operator channels
> become the focus again. This note captures the design so nothing is lost.

## Why this exists

Slice 5g built the Telegram operator channel; 5g-iv made inbound opt-in and added a
startup "discard the stale backlog" step. While testing, two wants surfaced:

1. A `global` message should be able to reach **all** running agents (broadcast).
2. A single agent should be able to **read from and write to multiple channels**.

Neither is possible with the relay's current delivery model.

## The current model (and why it blocks both)

The relay (`telegrambot`) multiplexes one Telegram chat into
many named channels. An inbound message is routed to exactly one channel by
`channels::split_channel`: a known `"<name>:"` prefix selects that channel; anything
else (no colon, or an unknown prefix) falls back to `global`, with the whole text as
the body.

Consumption is **status-based and destructive**: each `messages` row has a status that
goes `unread → read`. `GET /messages?channel=X` peeks the unread rows; `POST
/messages/drain` marks them `read`. Once *any* consumer drains a channel, those
messages are `read` — gone for every other consumer. berserker's poller does
peek-then-drain on its one configured channel.

Consequences:

- **Broadcast is impossible.** Two agents on `global` race; the first to drain wins,
  the other starves. (This is the message-theft race flagged in 5g-iv; 5g-iv's
  mitigation is "one channel per agent" + a startup warning, not a real fix.)
- **Multi-channel read is single-consumer per channel.** An agent could poll several
  channels, but each drain still steals from any other consumer of that channel.

## The key fact

Every `messages` row already has a **monotonic `id`** (`INTEGER PRIMARY KEY
AUTOINCREMENT`), and the `/history` archive is **append-only — never destroyed**. So
the data needed for cursor-based reads is already there; only the read *path* is
destructive.

## The proposed model: read by cursor, not by drain

Add one relay read:

```
GET /messages?channel=X&after_id=N
  → SELECT ... WHERE channel = X AND id > N ORDER BY id ASC
```

It ignores status entirely — it reads the append-only archive. Each **consumer tracks
its own `N`** (the highest id it has processed), per channel. Nothing is mutated on
read.

Both wants then fall out for free:

- **`global` → all agents (want 1):** every agent subscribed to `global` keeps its own
  cursor, so each sees every message exactly once. No theft, no fan-out, and **no
  server-side consumer registry** — the cursor lives on the agent side.
- **An agent reads many channels (want 2):** it keeps one cursor per subscribed
  channel and polls each with `after_id`.
- **An agent writes many channels:** `POST /send` already takes a `channel`; just
  expose an optional `channel` argument on `tg_notify`.
- **Bonus — it subsumes 5g-iv's discard-stale hack:** on start, set the cursor to the
  current max id, which skips the backlog. Same opt-in "don't replay" behavior, but
  clean (no drain, no separate discard call).

## Work split

- **Relay (`telegrambot`):** add the `after_id` read (a small addition — ids and the
  append-only archive already exist). Keep `/history` as-is. `drain` can stay for
  back-compat or be retired.
- **berserker:** subscribe to a *set* of channels (not just one); track a cursor per
  channel, **persisted in the session DB** so a resume does not replay; add the
  optional `channel` argument to `tg_notify`; retire the drain + discard-stale path
  once the cursor read lands.

## Scope discipline

This is pub/sub with consumer offsets — Kafka-lite. The minimal version is genuinely
small here because ids + the archive already exist. **Do not** build a server-side
subscription registry or delivery-tracking table; client-side cursors are enough.

## A cheap win available independently (no relay change)

`tg_notify(channel?)` — let an agent *write* to any channel today, since `POST /send`
already accepts a channel. Multi-channel *read* and broadcast still need the relay
cursor. (Not taken yet; noted so it is not forgotten.)

## Open question for the operator

Confirmed by reading the relay: naked (un-prefixed) messages land on `global`, so an
agent that wants prefix-free messaging can run on `--channel global` today (trade-off:
outbound renders as `global: …`, and `global` is the catch-all). The cursor model is
what makes prefix-free *and* multi-agent coexist cleanly.
