# Binance Market Data

- **We record Binance spot and USD-M perpetuals.**
- **Level book, diff stream.** Each market records `<symbol>@depth@100ms`,
  the levels that changed in the last 100 ms, joined to a REST depth snapshot
  by update id, and `<symbol>@trade`, one message per fill.
- **The recorder adds a book image every minute,** of every level it holds,
  so replay and a live consumer both have a complete book within a minute.
- **Trades lead the book.** A trade usually arrives before the book message
  that shows it, so the Engine applies each trade to its book on arrival.
- **Not every trade printed on the book.** USD-M sends about 8 trades a
  minute per symbol with trade type `X: NA` and zero price and size; they are
  archived but never reach a consumer.
- **Live-only.** Binance cannot be backfilled: a stopped recorder leaves a gap.

Order entry: [Binance Order Entry](../order-entry/binance.md).

## Contents

- [Instruments](#instruments)
- [Book and Trades](#book-and-trades)
- [Gaps and Validity](#gaps-and-validity)
- [Recording and Development](#recording-and-development)

## Instruments

- **Native ID: category and symbol.** Spot and USD-M list the same symbols,
  so each market is named by both: `{"category": "spot", "symbol":
  "BTCUSDT"}` or `{"category": "perp", "symbol": "BTCUSDT"}`. `perp` is the
  USD-M (quote-margined) perpetual.
- **Instrument ID:** spot is the symbol (`BINANCE.BTCUSDT`), a perpetual the
  symbol and `P` (`BINANCE.BTCUSDTP`), from `crates/venues/src/binance.rs`,
  with no exceptions.
- **Market definition:** each segment's header carries instrument, category,
  symbol, base, quote, tick size, and step size under `market_definition`.
  Older segments name their market through their market directory's sidecar;
  see [Market Definitions](../../architecture/market-definitions.md).
- **Units:** quantities are base units, so no `instrument-metadata.json`
  entry is needed.
- **Which markets can be recorded:** the recorder refuses a symbol the venue
  does not list, or a USD-M symbol that is not a quote-margined perpetual.

## Book and Trades

| | Spot | USD-M |
| --- | --- | --- |
| Endpoint | `wss://stream.binance.com:9443` | `wss://fstream.binance.com/public` |
| Streams | `<symbol>@depth@100ms` (or `<symbol>@depth20@100ms`), `<symbol>@trade` | `<symbol>@depth@100ms` (or `<symbol>@depth20@100ms`), `<symbol>@trade` |
| REST snapshot | `https://api.binance.com/api/v3/depth` | `https://fapi.binance.com/fapi/v1/depth` |

### The book

- **Diff depth is the default** (`<symbol>@depth@100ms`). Each message
  carries the levels that changed in the last 100 ms, each with its absolute
  quantity; zero removes the level. A REST depth snapshot, 1,000 levels a
  side by default, seeds the book they apply to. How the recorder joins them
  is in [Diff-stream sequencing](#diff-stream-sequencing).
- **Book images:** on start, after a lost diff, and on every round UTC minute
  while in sync, the recorder archives and publishes its whole book. A venue
  snapshot is applied whenever it arrives, so the minute image also replaces
  a consumer's book with the recorder's.
- **Rate:** at most 10 book messages a second per market. On the partial
  stream that was about 9 a second on ETH perp and 3 on MON perp (2026-10-24).
- **The partial stream** (`<symbol>@depth20@100ms`, with
  `BINANCE_BOOK_STREAM=partial`, and every recording until 2026-10-28) is a
  venue snapshot of the top 20 levels a side, up to every 100 ms. Each message
  replays as a whole book, so nothing links one message to the next. Twenty
  levels can be a small fraction of a basis point of BTC: about 1 bp on BTC
  and ETH perp and 90 bps on MON perp, and about $4 of a BTCUSDT book either
  side. Sampled at `BINANCE.BTCUSDTP` trades over an hour of 2026-10-20, a
  side of its book was empty on a third of the rows.

### How far the book reaches

From the recorder's minute images, 22:00 to 22:30 UTC on 2026-10-28. Past
the REST snapshot's 1,000 levels an image holds only levels a diff has set
since, so counts and reach there are lower bounds.

| | BTC | ETH | MON |
| --- | --- | --- | --- |
| Perp | 5,900 to 9,900 levels a side; the 1,000th about 16 bps; bids reach near zero | 4,900 to 8,700; the 1,000th about 47 bps; bids reach near zero | 660 bids and 1,000 asks; bids reach near zero |
| Spot | 1,100 to 1,800; the 1,000th about 25 to 130 bps; bids reach about 4,500 bps | 1,100 to 2,000; the 1,000th about 80 to 140 bps; bids reach about 4,500 bps | Not recorded |

- **The Engine keeps much less.** Replay and the strategy keep a Binance
  book only within `max_book_depth_bps` of the midpoint, 200 bps by default;
  see [Feed settings](../../concepts/strategies/config.md#feed-settings) and
  [How Much Book The Engine Keeps](../../concepts/market-data.md#how-much-book-the-engine-keeps).

### Trades

- **One message per fill** on `@trade`, with Binance's trade id, consecutive
  per symbol. The aggressor side comes from `m` (buyer is maker): `Sell` when
  true.
- **Only `X: MARKET` trades printed on the order book,** so only they reach
  a consumer (`level_events::is_book_trade_type`, run by both replay and the
  live stream). Any other trade is still archived and still takes a
  `publisher_sequence`; its envelope goes out with no updates, so the feed
  sees no gap.
- **`X: NA` trades** are about 8 a minute per USD-M symbol. In the sample
  every `NA` trade had zero price and size, while every `MARKET` trade had
  positive price and size. Some `NA` trade ids fall between the fills of one taker order, so
  they look like real fills whose price and size Binance withholds, not
  noise. In the perpetual simulation fixture's minute, 9 of 12,644 trades
  were zero prints; the exchange simulator ignores them rather than read one
  as a print through everything better, which is a whole side of the book.
- **`ADL` and `INSURANCE_FUND`** are documented for options. Neither appeared
  on USD-M and neither is an order-book trade, so both normalize to no
  updates too.
- **Recordings from before 2026-10-26 have no trade type.** Replay drops any
  trade without a positive price and size (`level_events::is_print`, which
  applies on every level venue), which in the sample is exactly the `NA`
  trades. An `ADL` or `INSURANCE_FUND` trade in those recordings carries a
  price and size, so it still replays as a print: nothing archived tells it
  from a `MARKET` trade.
- **`@trade`, not `@aggTrade`.** `@trade` keeps each fill's own time and an
  unbroken run of trade ids, and only it carries `X`; see
  [Aggregate trades](#aggregate-trades-aggtrade-not-subscribed).

### Trades against the book

- **Trades first, on both markets.** A perpetual's book message carries the
  venue's transaction time in milliseconds, as its trades do. In 30 minutes
  of BTCUSDT perp on 2026-10-22 (partial stream), no image stamped after a
  trade arrived before it, out of 218,780 trades; 470 (0.21%) arrived after
  an image stamped in the same millisecond. Spot images carry no venue time;
  in 30 minutes of spot BTCUSDT on 2026-10-25, 21,213 trades that cleared a
  level came before the image without it.
- **The Engine applies each trade to the book on arrival**
  (`SourceExchange::trades_lead_the_book`); see
  [Adjusting Books for Trades](../../concepts/market-data.md#adjusting-books-for-trades)
  and the examples in
  [Handling Leading Trades](../../analysis/leading-trades.md#binance-exact-batch-examples).
- **In simulation,** Binance has a `Levels` queue model with no book lead
  (`QueueModel::for_instrument`). Trades often print at a level posted and
  traded between two images; the model fills an order of ours resting there
  first, as it was there first. On the partial stream an order of ours
  0.25 bp from the midpoint was in view in 99% of images; at 0.5 bp, about a
  third. See
  [Level Venue Measurements](../../concepts/simulator-fill-model/level-venue-measurements.md#binance-spot-and-perpetual).

### Clock

- **Replay runs on `receivedTimestampNs`,** the recorder's clock when the
  message arrived; live runs on the strategy's receive time. See
  [Which Clock A Packet Runs On](../../concepts/market-data.md#which-clock-a-packet-runs-on).
- **Venue times are kept** as `timestampNs` (trade time `T`, or a book's
  transaction time `T`) and `eventTimestampNs` (event time `E`, when Binance
  sent the message). Observed `E - T`: trades p50 1 ms, p99 28 ms on spot and
  p50 0 ms, p99 6 ms on USD-M; USD-M partial depth p50 2 ms, p99 22 ms.
- **Spot sends no venue time on its partial book,** so a spot partial book
  record's `timestampNs` is the recorder's receive time.

## Gaps and Validity

- **A lost diff empties the book.** A diff that breaks the update-id
  sequence means one was lost. The recorder archives and publishes an empty
  `Snapshot`, so a consumer sees no book rather than a wrong one; holds the
  diffs from there on, applying nothing to a book known to be wrong; and
  fetches a new REST snapshot, retrying from 0.5 s and backing off to 30 s. A
  snapshot too old to bridge the held diffs is fetched again the same way.
- **Seeding:** replay seeds from the newest archived snapshot within 15
  minutes before its start (`replay::level_archive`), then applies the events
  after it, so its book is complete from the first packet. A live feed waits
  for a book image rather than seeding from level updates, so it is complete
  within 60 seconds. On the partial stream every message is a whole book. See
  [How each venue seeds](../../architecture/market-data-feeds.md#how-each-venue-seeds).
- **On the partial stream,** a `previousFinalUpdateId` that is not the
  previous record's `sourceSequence` means a book message was lost. Nothing
  acts on that: the next message is a whole book.
- **A disconnect or restart is a gap.** Binance is live-only: a stopped
  recorder leaves a gap only an independent recording can fill. The recorder
  exits when the connection ends, the service manager restarts it, and the
  restart resubscribes and fetches a new snapshot.
- **Feed validity** (unseeded, stale, crossed, gapped) is common to every
  venue; see [Feed Validity](../../architecture/feed-validity.md).

## Recording and Development

### Recorder

- **Binary:** `binance_recorder` (`crates/market_data/src/binance/`), run as
  `monte-recorder-binance-spot` and `monte-recorder-binance-perp`, one
  unit per category, generated from the production services config. Shared
  settings are in
  [Live Recording Setup](../../operations/recorder-setup/README.md).
- **Recorded instruments:** the file `MARKET_DATA_RECORDED_INSTRUMENTS`
  names lists each market by category and Binance symbol:

  ```json
  {
    "instruments": [
      { "category": "spot", "symbol": "BTCUSDT" },
      { "category": "perp", "symbol": "BTCUSDT" }
    ]
  }
  ```

  A unit with `BINANCE_CATEGORY` set refuses an entry of the other category.
- **Lookup:** at startup and whenever the file changes, the recorder looks
  each market up on `exchangeInfo` (spot `/api/v3`, USD-M `/fapi/v1`, under
  the REST URLs below).

| Variable | Default |
| --- | --- |
| `BINANCE_CATEGORY` | |
| `BINANCE_WS_URL` | |
| `BINANCE_SPOT_WS_URL` | `wss://stream.binance.com:9443` |
| `BINANCE_USDM_WS_URL` | `wss://fstream.binance.com/public` |
| `BINANCE_PERP_WS_URL` | |
| `BINANCE_BOOK_STREAM` | `diff` |
| `BINANCE_DEPTH_LEVELS` | `20` |
| `BINANCE_DEPTH_INTERVAL` | `100ms` |
| `MARKET_DATA_RECORD_NATIVE_BBO` | `false` |
| `BINANCE_SPOT_REST_URL` | `https://api.binance.com` |
| `BINANCE_USDM_REST_URL` | `https://fapi.binance.com` |
| `BINANCE_DEPTH_SNAPSHOT_LIMIT` | `1000` |

- **`BINANCE_BOOK_STREAM`** is `diff` or `partial`.
- **`BINANCE_DEPTH_LEVELS`** applies to the partial stream.
- **The REST URLs** also serve the diff stream's depth snapshots.
- **`BINANCE_WS_URL`** is a fallback for both websocket URLs;
  `BINANCE_PERP_WS_URL` is an alias for `BINANCE_USDM_WS_URL`.

### Output

On USD-M, `MARKET_DATA_RECORD_NATIVE_BBO=true` also records
`<symbol>@bookTicker` as one-level snapshots under `binance/usdm/bbo/<symbol>/`
and publishes them on the `bbo` NATS channel. Each row preserves `u`, `T`,
`E`, socket receive time, and both top-level prices and quantities. Select
this archive with `feed_replay --native-bbo`. Regular replay reads `events/`.

```text
MARKET_DATA_ROOT/binance/<category>/events/<symbol>/YYYY/MM/DD/START_STOP.avro
```

`<category>` is `spot` or `usdm`: a `perp` entry records under `usdm`.

### Connection and archiving

- **Connection.** Each market subscribes to two streams on one combined
  connection (`/stream?streams=...`), which wraps every message as
  `{"stream": "<name>", "data": {...}}`. The book stream is the diff-depth
  stream unless `book_stream` is `partial`.
- **"Archived"** below means written to the segment under the named record
  field, from `crates/market_data/schemas/binance_market_event.avsc`. Every
  record also archives `receivedTimestampNs`, the recorder's clock when the
  message arrived, which replay runs on.
- **Nothing is filtered on the way in.** The recorder archives every message
  it can parse, and every field the record does not already carry (the three
  it drops are each reconstructible from what it keeps), so a decision about
  what a message means can be revisited against the recording. Only the
  normalizer decides what reaches a consumer, and replay and the live stream
  run the same one.
- **New fields surface.** A field Binance starts sending that is not in the
  tables below is reported once per category and stream rather than silently
  dropped.
- **Source of the field lists.** Trade and partial-depth fields and observed
  values come from 150 seconds of BTCUSDT, ETHUSDT and SOLUSDT on both
  markets, recorded from Hetzner on 2026-10-26 with the recorder's own
  endpoints and subscriptions. Binance does not document the USD-M `@trade`
  stream, and documents `X` only for options.

### Trade fields (`@trade`)

| Field | Spot | USD-M | Meaning | Observed | Recorder |
| --- | --- | --- | --- | --- | --- |
| `e` | yes | yes | Event type | Always `trade` | Dropped: the record's `eventType` says which stream it came from |
| `E` | yes | yes | Event time: when Binance sent the message | `E - T` p50 1 ms, p99 28 ms on spot; p50 0 ms, p99 6 ms on USD-M | Archived as `eventTimestampNs` |
| `T` | yes | yes | Trade time | | Archived as `timestampNs` |
| `s` | yes | yes | Symbol | | Archived as `symbol` |
| `t` | yes | yes | Trade id, consecutive per symbol | | Archived as `sourceSequence` and `tradeId` |
| `p` | yes | yes | Price | `0` on every `X: NA` trade | Archived as `price` |
| `q` | yes | yes | Quantity | `0` on every `X: NA` trade | Archived as `size` |
| `m` | yes | yes | Whether the buyer was the maker | | Archived as `buyerIsMaker`, and as the aggressor `side` (`Sell` when true) |
| `M` | yes | no | Documented as "Ignore" | Always `true` | Archived as `ignore` |
| `X` | no | yes | Trade type | `MARKET` or `NA` | Archived as `tradeType`; a trade whose type is not `MARKET` normalizes to no updates |
| `st` | no | yes | Undocumented | Always `1` | Archived as `st` |

### Diff-stream sequencing

The recorder joins the diffs to the REST snapshot by Binance's "How to manage
a local order book correctly"
([spot](https://developers.binance.com/docs/binance-spot-api-docs/web-socket-streams),
[USD-M](https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly)),
as `binance::book_sync` implements it:

| | Spot | USD-M |
| --- | --- | --- |
| Diffs the snapshot already holds | `u <= lastUpdateId` | `u < lastUpdateId`, and the one with `u == lastUpdateId` |
| First diff applied | `U <= lastUpdateId + 1` and `u > lastUpdateId` | `U <= lastUpdateId <= u` |
| Each later diff | `U <= previous u + 1` | `pu == previous u` |

What the archive holds, as `binance::diff_book` writes it:

| Record | Payload | `sourceSequence` | `receivedTimestampNs` |
| --- | --- | --- | --- |
| A REST snapshot that bridged | `Snapshot`, the snapshot's levels | `lastUpdateId` | When it was accepted |
| The diffs held for it that follow it | `L2Update` | `u` | When the snapshot was accepted, so they replay in its packet. Their own `E` and `T` are kept |
| Each diff that continues the book | `L2Update` | `u` | When it arrived |
| A lost diff | `Snapshot`, empty | null | When the diff that showed the loss arrived |
| Every round UTC minute in sync | `Snapshot`, the recorder's whole book | The last `u` it holds | When it was written |

- **Diffs the snapshot already holds,** and diffs that arrive before the
  first snapshot bridges, are not archived on their own: the archive and the
  live stream carry the book only as it is in sync.
- **The minute image** lets a replay start from the newest one at or before
  its start (`replay::level_archive`) and a live consumer seed within a
  minute.

### Diff depth fields (`@depth@100ms`)

| Field | Spot | USD-M | Meaning | Recorder |
| --- | --- | --- | --- | --- |
| `e` | yes | yes | Event type, always `depthUpdate` | Dropped |
| `E` | yes | yes | Event time | Archived as `eventTimestampNs`, and as `timestampNs` if `T` is missing |
| `T` | no | yes | Transaction time | Archived as `timestampNs` |
| `s`, `ps` | `s` | both | Symbol, pair | Dropped: the recorder takes the symbol from the stream name |
| `U` | yes | yes | First update id in the diff | Archived as `firstUpdateId` |
| `u` | yes | yes | Final update id in the diff | Archived as `sourceSequence` |
| `pu` | no | yes | The previous diff's `u` | Archived as `previousFinalUpdateId` |
| `b`, `a` | yes | yes | `[price, quantity]` levels that changed | Archived as `payload.changes`, bids then asks |
| `st` | no | yes | Undocumented | Archived as `st` |

### Partial depth fields (`@depth20@100ms`)

Used with `book_stream` `partial`, and in recordings before the diff stream.

| Field | Spot | USD-M | Meaning | Observed | Recorder |
| --- | --- | --- | --- | --- | --- |
| `lastUpdateId` | yes | no | Book update id the snapshot reflects | | Archived as `sourceSequence` |
| `bids`, `asks` | yes | no | `[price, quantity]` levels, best first | | Archived as `payload.bids`, `payload.asks` |
| `e` | no | yes | Event type | Always `depthUpdate` | Dropped: the record's `eventType` says which stream it came from |
| `E` | no | yes | Event time | `E - T` p50 2 ms, p99 22 ms | Archived as `eventTimestampNs`, and as `timestampNs` only if `T` is missing |
| `T` | no | yes | Transaction time | | Archived as `timestampNs` |
| `s` | no | yes | Symbol | | Dropped: the recorder takes the symbol from the stream name |
| `ps` | no | yes | Pair | Always equal to `s` | Dropped: it says nothing `s` does not |
| `U` | no | yes | First book update id the snapshot covers | | Archived as `firstUpdateId`, and as `sourceSequence` only if `u` is missing |
| `u` | no | yes | Last book update id the snapshot covers | | Archived as `sourceSequence` |
| `pu` | no | yes | The previous message's `u` | Equal to the previous `u` in all 4,272 messages checked | Archived as `previousFinalUpdateId` |
| `b`, `a` | no | yes | `[price, quantity]` levels, best first | | Archived as `payload.bids`, `payload.asks` |
| `st` | no | yes | Undocumented | Always `1` | Archived as `st` |

### Aggregate trades (`@aggTrade`, not subscribed)

Not recorded; kept here for comparison. It merges one taker order's fills at
one price into a message. On USD-M it is served from
`wss://fstream.binance.com/market`, not `/public` where `@trade` is.

| Field | Spot | USD-M | Meaning |
| --- | --- | --- | --- |
| `e`, `E`, `s`, `p`, `T`, `m` | yes | yes | As on `@trade` |
| `a` | yes | yes | Aggregate trade id |
| `q` | yes | yes | Total quantity |
| `f`, `l` | yes | yes | First and last `@trade` ids merged |
| `nq` | no | yes | `q` without fills against RPI (Retail Price Improvement) orders (from 2025-12-31) |
| `M` | yes | no | As on `@trade` |
| `st` | no | yes | As on `@trade` |

- Over 90 seconds it carried a third to an eighth as many messages as
  `@trade` on USD-M, and a fifth to a sixth on spot.
- Every aggregate's `q` equalled the sum of its `@trade` fills, `nq` always
  equalled `q`, and no `X: NA` trade added to an aggregate.

### Backfill

None: Binance is live-only. See
[Data Backfill](../../operations/data-backfill/README.md).

### Venue documentation

- [Binance Spot WebSocket streams](https://developers.binance.com/docs/binance-spot-api-docs/web-socket-streams)
- [Binance USD-M Futures: managing a local order book](https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/How-to-manage-a-local-order-book-correctly)
- [Binance USD-M Futures partial book depth streams](https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams/Partial-Book-Depth-Streams)
