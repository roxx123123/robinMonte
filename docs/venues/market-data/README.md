# Market Data

What each venue publishes and how we record it: data granularity, how trades
relate to the book, which clock a packet runs on, and what a disconnect loses.
Each page ends with Recording and Development notes for whoever runs or
changes the recorder.

- What a venue sends in general, packet clocks, book corrections, and when a
  feed is invalid: [Market Data](../../concepts/market-data.md).
- Running recorders (shared environment, supervision, repair):
  [Live Recording Setup](../../operations/recorder-setup/README.md).
- How segments are stored and replayed:
  [Market Data Storage and Replay Specification](../../reference/market-data-spec/README.md).

| Venue | Chain | Data granularity | Order entry |
| --- | --- | --- | --- |
| [Kuru (KURU2)](kuru2.md) | Monad | Order by order | [Yes](../order-entry/kuru2.md) |
| [Perpl](perpl.md) | Monad | Order by order | [Yes](../order-entry/perpl.md) |
| [HelloTrade](hellotrade.md) | Monad | Levels | [Yes](../order-entry/hellotrade.md) |
| [Crystal](crystal.md) | Monad | Order by order | [Yes](../order-entry/crystal.md) |
| [Hyperliquid](hyperliquid.md) | Hyperliquid | Levels | [Yes](../order-entry/hyperliquid.md) |
| [Lighter](lighter.md) | Lighter | Levels | [Yes](../order-entry/lighter.md) |
| [Uniswap v3 (UNIV3)](univ3.md) | Monad | Levels, drawn from each pool | No |
| [Uniswap v4 (UNIV4)](univ4.md) | Monad | Levels, drawn from each pool | No |
| [Aster](aster.md) | Off-chain | Levels | No |
| [Binance](binance.md) | Off-chain | Levels | [Yes](../order-entry/binance.md) |
| [Bitget](bitget.md) | Off-chain | Levels | No |
| [Bybit](bybit.md) | Off-chain | Levels | [Yes](../order-entry/bybit.md) |
| [Crypto.com (CDC)](cdc.md) | Off-chain | Levels | No |
| [Coinbase](coinbase.md) | Off-chain | Levels | [Yes](../order-entry/coinbase.md) |
| [Gate](gate.md) | Off-chain | Levels | No |
| [Kraken](kraken.md) | Off-chain | Levels | [Yes](../order-entry/kraken.md) |
| [KuCoin](kucoin.md) | Off-chain | Levels | No |
| [OKX](okx.md) | Off-chain | Levels | [Yes](../order-entry/okx.md) |
| [Upbit](upbit.md) | Off-chain | Levels | No |
| [NASDAQ](nasdaq.md) (via Databento) | Off-chain | Top of book, levels, order by order | No |
| [NYSE](nyse.md) (via Databento) | Off-chain | Levels, order by order | No |
| [NYSE Arca](arca.md) (via Databento) | Off-chain | Levels, order by order | No |
| [Cboe BZX (BATS)](bats.md) (via Databento) | Off-chain | Levels, order by order | No |
| [Cboe EDGX](edgx.md) (via Databento) | Off-chain | Levels, order by order | No |
| [IEX](iex.md) (via Databento) | Off-chain | Top of book | No |
| [Databento blended markets](databento.md) (`EQUS.MINI`) | Off-chain | Top of book | No |
| [Kuru](kuru.md) (retired; archived data only) | Monad | Order by order | No |
