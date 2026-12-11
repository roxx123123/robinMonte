# Aster Market Data

The Aster recorder follows USDT perpetual order books and aggregate trades on
the public Futures V3 feed. `LTCUSDT` is named `ASTER.LTCUSDTP`. Each segment
carries the market definition looked up in Aster's exchange information API.

## Book and trades

The recorder subscribes to `depth@100ms` and `aggTrade` on one combined
WebSocket. It seeds each book from a REST depth snapshot, then applies
absolute quantities in the order defined by the venue's update IDs. A zero
quantity removes the price level. A gap invalidates the live book until a
fresh snapshot bridges the buffered updates. The recorder also emits a local
book image every minute so a replay can start close to its requested time.

Trade records preserve the aggregate ID, first and last individual trade IDs,
buyer-is-maker flag, and quantity. Sizes are in base units. The side in the
archive is the aggressor side. For both book updates and trades, `T` is the
venue timestamp, `E` is the publish timestamp, and the socket receive time
orders replay. Aster uses receive time for research until longer recordings
characterize the delay of both streams.

## Recording and development

Run `aster_recorder` with `MARKET_DATA_RECORDED_INSTRUMENTS` pointing at a file
containing `{"instruments":[{"category":"perp","symbol":"LTCUSDT"}]}`. Set
`MARKET_DATA_ROOT` and `MARKET_DATA_SEGMENT_SPOOL` as for other recorders. Each
market writes 15-minute Avro segments under `aster/usdm/events/<symbol>/`.
Restart the recorder to remove an instrument. New instruments can be added
while it is running.

Set `MARKET_DATA_RECORD_NATIVE_BBO=true` to also subscribe to `bookTicker`.
The recorder saves each one-level snapshot under `aster/usdm/bbo/<symbol>/`
and publishes it on the `bbo` NATS channel. Each row preserves the bid and
ask prices and sizes, update ID `u`, venue transaction time `T`, venue publish
time `E`, and socket receive time. Use `feed_replay --native-bbo` for this
stream. The regular replay reads depth and trades from `events/`.

[Aster Futures V3 WebSocket Market Data](https://asterdex.github.io/aster-api-website/futures-v3/websocket-market-streams/)
