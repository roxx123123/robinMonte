// Keep prices in place before recentering. This tracks book changes, not trades.
//
// A held price whose level has left the book keeps an empty row only if it
// traded (`traded`, the prices with a trade still fading), so the Trades
// column explains the gap. A level that was cancelled drops out at once and
// the next deeper level takes its place: on a venue that requotes several
// times a second, holding those rows left the ladder full of unexplained
// gaps.
window.LadderMotion = class LadderMotion {
  constructor() {
    this.states = new Map();
    this.tradeStates = new Map();
  }

  limitRows(view, depth) {
    return {...view, upper: view.upper.slice(-depth), lower: view.lower.slice(0, depth)};
  }

  quote(book) {
    const bid = Number(book.bids?.[0]?.price);
    const ask = Number(book.asks?.[0]?.price);
    return {bid: Number.isFinite(bid) ? bid : null, ask: Number.isFinite(ask) ? ask : null};
  }

  remember(state, book, normal) {
    const levels = new Map();
    for (const [side, cls] of [['bids', 'bid-row'], ['asks', 'ask-row']]) {
      const current = book[side] || [];
      const worst = Number(current.at(-1)?.price);
      // Absence beyond the transmitted depth does not confirm a removal.
      // An empty side, however, clears every remembered level on that side.
      for (const [price, row] of state.memory || []) {
        if (row.cls === cls && current.length && (side === 'bids' ? price < worst : price > worst)) {
          levels.set(price, {...row, stale: true});
        }
      }
    }
    for (const [side, cls] of [['asks', 'ask-row'], ['bids', 'bid-row']]) {
      for (const row of book[side] || []) levels.set(Number(row.price), {...row, cls});
    }
    // Remember only prices needed by the current display or transition.
    const visible = new Set([
      ...state.rows.upper, ...state.rows.lower,
      ...(state.heldRows?.upper || []), ...(state.heldRows?.lower || []),
      ...normal.upper, ...normal.lower,
    ].map(row => Number(row.price)));
    for (const price of state.recenter?.prices || []) visible.add(price);
    state.memory = new Map([...levels].filter(([price]) => visible.has(price)));
    state.levels = levels;
  }

  recenter(state, book, normal, now) {
    const transition = state.recenter;
    const target = new Map([...normal.upper, ...normal.lower].map(row => [Number(row.price), row]));
    const live = state.levels;
    // Drop confirmed removals during recentering: on the preserved side all
    // of them, elsewhere those that did not trade. Levels outside the update
    // range remain in browser memory.
    const traded = state.traded || new Set();
    const ordered = [...transition.prices].sort((a, b) => b - a);
    let removedUpper = 0;
    ordered.forEach((price, index) => {
      if ((transition.preservedPrices.has(price) || !traded.has(price))
          && !live.has(price) && !target.has(price)) {
        transition.prices.delete(price);
        if (index < transition.split) removedUpper++;
      }
    });
    transition.split -= removedUpper;
    const quote = this.quote(book);
    const center = quote.bid !== null && quote.ask !== null ? (quote.bid + quote.ask) / 2
      : quote.bid ?? quote.ask ?? 0;
    if (now >= transition.nextStep) {
      const outgoing = [...transition.prices].filter(price => !target.has(price))
        .sort((a, b) => Math.abs(b - center) - Math.abs(a - center));
      const incoming = [...target.keys()].filter(price => !transition.prices.has(price))
        .sort((a, b) => Math.abs(a - center) - Math.abs(b - center));
      // Recompute the target each step, but never extend the 400 ms deadline.
      const stepsLeft = Math.max(1, Math.ceil((transition.end - now) / 50));
      const batch = Math.max(1, Math.ceil(Math.max(outgoing.length, incoming.length) / stepsLeft));
      for (const price of outgoing.slice(0, batch)) transition.prices.delete(price);
      for (const price of incoming.slice(0, batch)) transition.prices.add(price);
      transition.nextStep = now + 50;
    }
    const complete = transition.prices.size === target.size
      && [...transition.prices].every(price => target.has(price));
    if (complete || now >= transition.end || window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) {
      state.recenter = null;
      state.quote = quote;
      state.rows = normal;
      state.memory = new Map([...normal.upper, ...normal.lower].map(row => [Number(row.price), row]));
      return normal;
    }
    const shown = [...transition.prices].sort((a, b) => b - a)
      .map(price => live.get(price) || target.get(price) || {price, quantity: 0, cls: 'emptied-row'});
    return this.limitRows({
      upper: shown.slice(0, transition.split), lower: shown.slice(transition.split),
      held: true, recentering: true,
      outsideAsk: quote.ask !== null && !transition.prices.has(quote.ask) ? quote.ask : null,
      outsideBid: quote.bid !== null && !transition.prices.has(quote.bid) ? quote.bid : null,
    }, state.depth);
  }

  layout(instrument, book, normal, depth, now = performance.now(), traded = new Set()) {
    const previous = this.states.get(instrument)?.display;
    const target = this.targetLayout(instrument, book, normal, depth, now, traded);
    const state = this.states.get(instrument);
    if (!state) return target;
    if (!previous || !target.held || target.recentering
        || window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) {
      state.sweep = null;
      state.display = target;
      return target;
    }
    const desired = new Map([...target.upper, ...target.lower].map(row => [Number(row.price), row]));
    const shown = new Map([...previous.upper, ...previous.lower].map(row => [Number(row.price), row]));
    const isLevel = row => row && (row.cls === 'bid-row' || row.cls === 'ask-row');
    // Refresh quantities at once. Only changes of price or side are stepped.
    for (const [price, row] of shown) {
      const next = desired.get(price);
      if (next?.cls === row.cls) shown.set(price, next);
      else if (!isLevel(row)) {
        if (!next) shown.delete(price);
        else if (!isLevel(next)) shown.set(price, next);
      }
    }
    for (const [price, row] of desired) {
      if (!shown.has(price) && !isLevel(row)) shown.set(price, row);
    }
    const outgoing = cls => [...shown.values()].filter(row => row.cls === cls
      && desired.get(Number(row.price))?.cls !== cls);
    const incoming = cls => [...desired.values()].filter(row => row.cls === cls
      && shown.get(Number(row.price))?.cls !== cls);
    const pending = () => Math.max(...['bid-row', 'ask-row'].flatMap(cls =>
      [outgoing(cls).length, incoming(cls).length]));
    if (pending() && !state.sweep) state.sweep = {nextStep: now, end: now + 180};
    const sweep = state.sweep;
    if (sweep && now >= sweep.end) {
      state.sweep = null;
      state.display = target;
      return target;
    }
    if (sweep && now >= sweep.nextStep) {
      const stepsLeft = Math.max(1, Math.ceil((sweep.end - now) / 30));
      const batch = Math.max(1, Math.ceil(pending() / stepsLeft));
      // Remove from the inside out. Add improved prices from the old best
      // towards the new best, pairing one removal with one addition per side.
      for (const cls of ['ask-row', 'bid-row']) {
        const direction = cls === 'ask-row' ? 1 : -1;
        const removed = outgoing(cls).sort((a, b) => direction * (a.price - b.price));
        for (const row of removed.slice(0, batch)) {
          const price = Number(row.price);
          if (desired.has(price)) shown.set(price, {price, quantity: 0, cls: 'emptied-row'});
          else shown.delete(price);
        }
      }
      for (const cls of ['bid-row', 'ask-row']) {
        const direction = cls === 'bid-row' ? 1 : -1;
        const added = incoming(cls).sort((a, b) => direction * (a.price - b.price));
        for (const row of added.slice(0, batch)) {
          // Do not draw a new level across an old opposite-side level that
          // has not yet reached its removal step.
          const blocked = [...shown.values()].some(other => cls === 'bid-row'
            ? other.cls === 'ask-row' && Number(other.price) <= Number(row.price)
            : other.cls === 'bid-row' && Number(other.price) >= Number(row.price));
          if (!blocked) shown.set(Number(row.price), row);
        }
      }
      sweep.nextStep = now + 30;
    }
    if (!pending()) {
      state.sweep = null;
      state.display = target;
      return target;
    }
    const upperPrices = new Set(target.upper.map(row => Number(row.price)));
    const lowerPrices = new Set(target.lower.map(row => Number(row.price)));
    for (const row of previous.upper) {
      if (!lowerPrices.has(Number(row.price))) upperPrices.add(Number(row.price));
    }
    const rows = [...shown.values()].sort((a, b) => b.price - a.price);
    state.display = this.limitRows({...target,
      upper: rows.filter(row => upperPrices.has(Number(row.price))),
      lower: rows.filter(row => !upperPrices.has(Number(row.price))),
    }, depth);
    return state.display;
  }

  targetLayout(instrument, book, normal, depth, now = performance.now(), traded = new Set()) {
    if (book.valid === false) {
      this.states.delete(instrument);
      return normal;
    }
    const quote = this.quote(book);
    let state = this.states.get(instrument);
    if (!state || state.depth !== depth) {
      state = {quote, depth, rows: normal, deadline: null, motion: null};
      this.states.set(instrument, state);
      this.remember(state, book, normal);
      return normal;
    }
    this.remember(state, book, normal);
    state.traded = traded;
    if (state.recenter) return this.recenter(state, book, normal, now);
    const changed = quote.bid !== state.quote.bid || quote.ask !== state.quote.ask;
    if (!changed) {
      // A reversal cancels the pending recenter rather than announcing a move
      // that no longer exists. Quiet quantity changes still update every row.
      state.deadline = null;
      state.heldRows = null;
      state.rows = normal;
      state.memory = new Map([...normal.upper, ...normal.lower].map(row => [Number(row.price), row]));
      return normal;
    }
    if (state.deadline === null) state.deadline = now + 1000;
    const lastRows = state.heldRows || state.rows;
    const oldRows = [...lastRows.upper, ...lastRows.lower];
    const oldPrices = oldRows.map(row => Number(row.price));
    const low = Math.min(...oldPrices), high = Math.max(...oldPrices);
    const outside = [quote.bid, quote.ask].some(price => price !== null && (price < low || price > high));
    const levels = state.levels;
    // A shown price whose level is gone keeps its row only if it traded.
    const kept = price => levels.has(price) || traded.has(price);
    const heldPrices = new Set(oldPrices.filter(kept));
    for (const price of levels.keys()) {
      if (price >= low && price <= high) heldPrices.add(price);
    }
    // Preserve the old split: newly improved bids can occupy old ask rows.
    const split = state.rows.lower.length ? Number(state.rows.lower[0].price) : -Infinity;
    const held = {upper: [], lower: [], held: true};
    for (const price of [...heldPrices].sort((a, b) => b - a)) {
      const row = levels.get(price) || {price, quantity: 0, cls: 'emptied-row'};
      (price > split ? held.upper : held.lower).push(row);
    }
    // Fill the rows cancelled levels left with the next deeper levels, so
    // the ladder keeps its height.
    const deeper = (rows, count, cls, outward) => {
      const extra = [...levels.values()]
        .filter(row => row.cls === cls && !heldPrices.has(Number(row.price))
          && (outward > 0 ? Number(row.price) > high : Number(row.price) < low))
        .sort((a, b) => outward * (a.price - b.price))
        .slice(0, Math.max(0, count - rows.length));
      return [...rows, ...extra].sort((a, b) => b.price - a.price);
    };
    held.upper = deeper(held.upper, lastRows.upper.length, 'ask-row', 1);
    held.lower = deeper(held.lower, lastRows.lower.length, 'bid-row', -1);
    // A wiped visible side keeps its slots until the existing deadline.
    // Improved opposite-side prices may fill those slots even beyond the old
    // range, but never pull in deeper levels on the side that stayed visible.
    const originalAsks = state.rows.upper.filter(row => row.cls === 'ask-row');
    const originalBids = state.rows.lower.filter(row => row.cls === 'bid-row');
    const askHigh = Math.max(...originalAsks.map(row => Number(row.price)));
    const bidLow = Math.min(...originalBids.map(row => Number(row.price)));
    // Only a side some of whose shown levels traded away is held as wiped;
    // one that was cancelled recenters like any other move.
    const someTraded = rows => rows.some(row => traded.has(Number(row.price)));
    const asksWiped = originalAsks.length > 0 && (quote.ask === null || quote.ask > askHigh)
      && someTraded(originalAsks);
    const bidsWiped = originalBids.length > 0 && (quote.bid === null || quote.bid < bidLow)
      && someTraded(originalBids);
    const fillSlots = (old, incoming, count) => {
      const selected = incoming.slice(0, count);
      const selectedPrices = new Set(selected.map(row => Number(row.price)));
      for (const row of old) {
        if (selected.length >= count) break;
        if (!selectedPrices.has(Number(row.price)) && traded.has(Number(row.price))) {
          selected.push({price: Number(row.price), quantity: 0, cls: 'emptied-row'});
          selectedPrices.add(Number(row.price));
        }
      }
      return selected.sort((a, b) => b.price - a.price);
    };
    if (asksWiped) {
      held.upper = fillSlots(lastRows.upper, [...levels.values()]
        .filter(row => row.cls === 'bid-row' && Number(row.price) > state.quote.bid)
        .sort((a, b) => b.price - a.price), state.rows.upper.length);
      held.lower = state.rows.lower.map(row => levels.get(Number(row.price))).filter(Boolean);
      held.outsideAsk = quote.ask;
    } else if (bidsWiped) {
      held.lower = fillSlots(lastRows.lower, [...levels.values()]
        .filter(row => row.cls === 'ask-row' && Number(row.price) < state.quote.ask)
        .sort((a, b) => a.price - b.price), state.rows.lower.length);
      held.upper = state.rows.upper.map(row => levels.get(Number(row.price))).filter(Boolean);
      held.outsideBid = quote.bid;
    }
    // New prices and empty rows share the same fixed display slots.
    held.upper = held.upper.slice(-depth);
    held.lower = held.lower.slice(0, depth);
    // Recenter immediately only when the new best is outside the held range.
    const holdWipedSide = asksWiped || bidsWiped;
    if (now < state.deadline && (holdWipedSide || !outside)) {
      state.heldRows = held;
      return held;
    }

    const previous = state.quote;
    const delta = previous.bid !== null && previous.ask !== null && quote.bid !== null && quote.ask !== null
      ? (quote.bid + quote.ask - previous.bid - previous.ask) / 2 : 0;
    const bidCleared = previous.bid !== null && quote.bid === null;
    const askCleared = previous.ask !== null && quote.ask === null;
    const direction = bidCleared && askCleared ? 0 : bidCleared ? -1 : askCleared ? 1 : Math.sign(delta);
    state.motion = {started: now, direction, delta,
      label: bidCleared && askCleared ? 'Book cleared' : bidCleared ? 'Bids cleared' : askCleared ? 'Asks cleared' : null};
    state.recenter = {
      prices: new Set([...lastRows.upper, ...lastRows.lower].map(row => Number(row.price))),
      split: lastRows.upper.length, nextStep: now, end: now + 400,
      preservedPrices: new Set((asksWiped ? state.rows.lower : bidsWiped ? state.rows.upper : [])
        .map(row => Number(row.price))),
    };
    state.heldRows = null;
    state.deadline = null;
    return this.recenter(state, book, normal, now);
  }

  nextDelay(now = performance.now()) {
    const deadlines = [...this.states.values()].flatMap(state => [
      state.deadline, state.sweep?.nextStep ?? null, state.recenter?.nextStep ?? null,

    ]).filter(deadline => deadline !== null);
    for (const state of this.tradeStates.values()) {
      for (const side of ['buy', 'sell']) {
        const cue = state[side];
        if (cue.queue.length) deadlines.push(cue.nextStep);
        if (cue.active) deadlines.push(cue.active.expires);
      }
    }
    // Rendering may pass a step's deadline. Run that step next instead of
    // dropping its timer and waiting for another market update.
    return deadlines.length ? Math.max(1, Math.min(...deadlines) - now) : null;
  }

  tradeCues(instrument, book, now, unixNow) {
    if (!book) {
      this.tradeStates.delete(instrument);
      return null;
    }
    let state = this.tradeStates.get(instrument);
    if (!state) {
      state = {seen: new Map(), buy: {queue: [], active: null, nextStep: now},
        sell: {queue: [], active: null, nextStep: now}};
      this.tradeStates.set(instrument, state);
    }
    const fresh = {buy: [], sell: []};
    for (const trade of book.trades || []) {
      const {side} = trade;
      const price = Number(trade.price), timestamp = Number(trade.last_trade_unix_ms);
      const age = Math.max(0, unixNow - timestamp);
      if (!fresh[side] || !Number.isFinite(price) || !Number.isFinite(age)
          || age >= 2000 || !(Number(trade.quantity) > 0)) continue;
      const key = `${side}|${price}`;
      const signature = `${timestamp}|${trade.count}|${trade.quantity}`;
      const seen = state.seen.get(key);
      if (seen && (timestamp < seen.timestamp || signature === seen.signature)) continue;
      state.seen.set(key, {signature, timestamp});
      fresh[side].push({price, timestamp, expires: now + 2000 - age});
    }
    for (const [key, seen] of state.seen) {
      if (unixNow - seen.timestamp >= 2000) state.seen.delete(key);
    }
    const newest = side => Math.max(-Infinity, ...fresh[side].map(trade => trade.timestamp));
    const buyTime = newest('buy'), sellTime = newest('sell');
    const latest = Math.max(buyTime, sellTime);
    if (latest > -Infinity && latest >= (state.latestTimestamp ?? -Infinity)) {
      // Totals can contain both sides. Use the newest side. Equal timestamps
      // cannot establish trade order; prefer a newly observed opposite side.
      const side = buyTime === sellTime ? (state.side === 'buy' ? 'sell' : 'buy')
        : buyTime > sellTime ? 'buy' : 'sell';
      if (side !== state.side) state[side].nextStep = now;
      state.side = side;
      state.latestTimestamp = latest;
    }
    for (const side of ['buy', 'sell']) {
      const cue = state[side];
      if (side !== state.side) {
        cue.queue = [];
        cue.active = null;
        cue.extreme = null;
        cue.frontier = null;
        continue;
      }
      if (cue.extreme?.expires <= now) {
        cue.active = null;
        cue.extreme = null;
        cue.frontier = null;
        cue.queue = [];
        cue.nextStep = now;
      }
      const incoming = fresh[side].sort((a, b) => side === 'buy' ? a.price - b.price : b.price - a.price);
      // Replace pending totals for the same price instead of replaying them.
      const updated = new Set(incoming.map(trade => trade.price));
      cue.queue = cue.queue.filter(trade => trade.expires > now && !updated.has(trade.price));
      if (cue.active?.expires <= now) cue.active = null;
      const advances = (price, previous) => previous == null
        || (side === 'buy' ? price >= previous : price <= previous);
      for (const trade of incoming) {
        if (advances(trade.price, cue.extreme?.price)) cue.extreme = trade;
      }
      if (incoming.length) {
        // Further trades keep the cue alive at this run's extreme, even if
        // their prices retreat. Only an opposite-side trade resets the run.
        const expires = Math.max(...incoming.map(trade => trade.expires));
        cue.extreme = {...cue.extreme, expires: Math.max(cue.extreme.expires, expires)};
        if (cue.active) cue.active = {...cue.active, expires: Math.max(cue.active.expires, expires)};
      }
      cue.queue.push(...incoming.filter(trade => advances(trade.price, cue.frontier)));
      cue.queue.sort((a, b) => side === 'buy' ? a.price - b.price : b.price - a.price);
      if (incoming.length && !cue.active && !cue.queue.length) cue.queue.push(cue.extreme);
      // Bound visual work if a snapshot covers many prices. The last price
      // still appears, and the queue cannot grow without limit.
      if (cue.queue.length > 32) cue.queue = [...cue.queue.slice(0, 31), cue.queue.at(-1)];
      if (cue.active?.expires <= now) cue.active = null;
      if (cue.queue.length && now >= cue.nextStep) {
        if (window.matchMedia?.('(prefers-reduced-motion: reduce)').matches) {
          cue.active = cue.queue.at(-1);
          cue.queue = [];
        } else {
          cue.active = cue.queue.shift();
        }
        cue.frontier = cue.active.price;
        cue.nextStep = now + 30;
      }
    }
    return state;
  }

  apply(root, books, formatPrice, now = performance.now(), unixNow = Date.now()) {
    const shown = new Set();
    for (const ladder of root.querySelectorAll('.ladder[data-instrument]')) {
      const instrument = ladder.dataset.instrument;
      shown.add(instrument);
      const book = books?.get(instrument);
      const cues = this.tradeCues(instrument, book, now, unixNow);
      if (!cues) continue;
      const viewport = ladder.querySelector('.book-scroll');
      if (!viewport) continue;
      const rows = new Map([...ladder.querySelectorAll('tr[data-price]')]
        .map(row => [Number(row.dataset.price), row]));
      for (const side of ['buy', 'sell']) {
        const trade = cues[side].active;
        if (!trade) continue;
        let row = rows.get(trade.price);
        // Prices inside the spread share the existing trade row.
        if (!row && trade.price > Number(book.bids?.[0]?.price)
            && trade.price < Number(book.asks?.[0]?.price)) row = ladder.querySelector('.spread-row');
        if (!row) continue;
        const bounds = row.getBoundingClientRect();
        const top = bounds.top - viewport.getBoundingClientRect().top + viewport.scrollTop
          + (bounds.height - 24) / 2;
        const arrow = document.createElement('span');
        arrow.className = `ladder-motion-arrow ladder-motion-${side === 'buy' ? 'up' : 'down'}`;
        arrow.textContent = side === 'buy' ? '↑' : '↓';
        arrow.role = 'img';
        arrow.ariaLabel = `${side === 'buy' ? 'Buy' : 'Sell'} trade at ${formatPrice(instrument, trade.price)}`;
        arrow.title = arrow.ariaLabel;
        arrow.style.top = `${top}px`;
        arrow.style.animationDelay = `-${Math.max(0, 2000 - (trade.expires - now))}ms`;
        viewport.append(arrow);
      }
    }
    for (const states of [this.states, this.tradeStates]) {
      for (const instrument of states.keys()) {
        if (!shown.has(instrument)) states.delete(instrument);
      }
    }
  }
};
