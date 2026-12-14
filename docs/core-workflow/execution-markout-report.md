# Execution & Markout Report

Include this section in every fill analysis, including a single-fill review.
It measures how much of the edge at order generation survives until execution
and how the market moves afterwards. Use the [post-trade records](./post-trade-analysis.md)
and the [markout definition](../glossary.md) throughout.

## Report layout

State the UTC+8 window (start inclusive, end exclusive), instruments, runs,
fill count, executed notional and fees. If runs started at different times,
say so. For a window spanning runs, include all overlapping runs and load
the initial state of orders already resting at the start.

Show this table twice, first in notional-weighted **bps**, then in **net
amounts** (USDT for USDT instruments). Repeat by instrument. Keep amounts
in different currencies separate unless the conversion is documented.

| Fill state | Eligible versions | Filled versions | Fill rate | Fills | Notional | Expected edge | Exchange estimate | Local Fill | 1s | 2s | 4s | 8s | 16s |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Normal | — | — | — | — | — | — | — | — | — | — | — | — | — |
| Amend in flight | — | — | — | — | — | — | — | — | — | — | — | — | — |
| Cancel in flight | — | — | — | — | — | — | — | — | — | — | — | — | — |
| Total | — | — | — | — | — | — | — | — | — | — | — | — | — |

Report **strategy PnL** separately by instrument and in total for the same
window. Use changes in cumulative PnL within each run and sum across resets.
State the time of the last available observation. PnL includes revaluation of
inventory carried into the window. Each markout column values the same fills
at a different time. Never add horizons or infer inventory PnL by subtracting
one horizon from strategy PnL.

## Fill rates and request timing

Reconstruct accepted order versions from actions and applied responses.
Key each version by run, instrument and internal order ID. A successful
amend creates a new version even when the venue order ID stays the same.
A rejected target never becomes a resting version. Deduplicate executions
by venue, instrument and fill ID within the account, including across reconnects.

Use the exchange fill timestamp for classification. Link an amend to its
`parent_internal_order_id` and a cancel to its target order. In flight means
`send_start_ts <= exchange_fill_ts < send_done_ts` on that version.
This measures the local request interval, including network time. It cannot
establish when the venue processed the request. Include a rejected request
if its send interval is valid. Do not count the old order's cancel response
from an amend as an independent cancel request.

| Row | Denominator | Numerator |
|---|---|---|
| Normal | All accepted versions live during the window | Versions with a fill outside both request intervals |
| Amend in flight | Distinct accepted targets of valid amend intervals overlapping the window | Targets filled during an amend interval |
| Cancel in flight | Distinct accepted targets of valid cancel intervals overlapping the window | Targets filled during a cancel interval |
| Total | All accepted versions live during the window, counted once | Versions with any fill, counted once |

- Fill rate is numerator divided by denominator. Count a partially filled
  version once per applicable row. Count each unique execution once in the
  Fills column and use its executed quantity. Row denominators overlap.
  Recompute totals from distinct IDs. Also show each state's share of all fills.
- Exclude requests with missing timestamps, send before decision, or end
  before start from in-flight denominators. Report exclusions by action.
  Check clock skew and boundary cases. If timing is ambiguous, both request
  types overlap on the target, or the target cannot be identified, add an
  **Unknown** row for affected fills. Include them in overall fill amounts.
  Do not silently classify them as normal.
- Keep zero-fill rows. Use 0% only for a known positive denominator with
  no fills. Use a dash for unavailable rates, missing marks and empty averages.
  For simulations without request timing, identify the unsupported columns.

## From order generation to markout

For a linear instrument let `q` be signed executed base quantity (buy positive,
sell negative), `p` the execution price, `L` the accepted limit price and
`fee` the actual fee in the quote currency (rebates negative). Executed
notional is `abs(q × p)`. Apply the instrument's contract conversion first
if quantities are in contracts.

1. **Expected edge (报价预期).** Use `q × (FV − L) − fee` with the fair value
   captured at the submit or successful amend that created the filled
   version. Keep the original limit price even if execution improved it.
   Never substitute a pending target's FV or price. This is a benchmark for
   the executed quantity, not a forecast of future markout.
2. **Exchange estimate (交易所 Fill).** Match the instrument's recorded BBO
   using exchange transaction time (Aster `T`, recorded as `timestampNs`).
   Take the latest update at or before the fill, breaking ties by highest
   source sequence. Record its age and the number of updates at that time.
   The last update can already reflect the trade. Label this as a proxy for
   the book at execution. Never use a future update or local receive time.
3. **Local Fill (0s).** Use the archived mark when the engine applied the fill.
   Show local application time minus exchange time as a diagnostic, including
   possible clock skew.
4. **1s, 2s, 4s, 8s, 16s.** Use archived net markouts timed from local fill
   application. Preserve missing or immature horizons. If reporting a separate
   exchange-time replay, label its clock and keep it separate from live results.

For steps 2–4 use the instrument's `Microprice` with
`exclude_own_orders: true`. For the exchange estimate reconstruct own
remaining sizes at the selected prices, applying fills through the matched
timestamp. Subtract those sizes from the BBO quantities. With external
sizes `B` at the bid and `A` at the ask, the mark is
`(ask × B + bid × A) / (B + A)`. If a side is exhausted, use a synchronized
external depth level if available, otherwise leave the estimate missing.
Reject crossed, stale, gapped or unverifiable books. State the freshness
cutoff (default age strictly below one second). Never substitute midpoint.

For each mark use `q × (mark − p) − fee`. Archived net amounts already
include fees. Sum unrounded amounts by column. Compute bps as
`10,000 × sum(net amount) / sum(executed notional)` **on the same valid
fills for that column**. Show coverage in fills and notional when incomplete.
Compare stages on their common sample when measuring edge loss.

## Review and reconciliation

- Reconcile fill IDs, quantities, fees and notional against the applied fill
  records. Cross-check the live archive and avoid cent-rounded display totals.
- Provide a drill-down for in-flight and anomalous executions with instrument,
  side, price, size, order version, send and return times, exchange fill time,
  local application time, matched BBO, own sizes, FV and horizon results.
- Discuss edge loss from generation to exchange time, the difference between
  exchange and local marks, the in-flight fill share, and 1s versus 16s
  recovery. State sample limits. These observations alone cannot establish
  the PnL that a faster amend or cancel would have produced.
