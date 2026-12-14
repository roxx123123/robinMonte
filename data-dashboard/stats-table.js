// Aggregate available hourly rows into UTC+8 days without changing the source rows.
function dailyStatsRows(rows) {
  const sumFields = ['trade_count', 'base_volume', 'notional', 'buy_notional',
    'sell_notional', 'packet_count', 'update_count'];
  const spreadFields = ['avg_bbo_spread_bps',
    ...[100, 1000, 10000, 25000, 50000, 100000].map(size => `spread_bps_${size}`)];
  const groups = new Map();
  for (const row of rows) {
    const key = JSON.stringify([row.instrument, row.date]);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(row);
  }
  return [...groups.values()].map(hours => {
    hours.sort((a, b) => a.hour - b.hour);
    const first = hours[0];
    const day = { instrument: first.instrument, date: first.date, start_price: first.start_price };
    for (const field of sumFields) {
      day[field] = hours.reduce((total, row) => total + (row[field] ?? 0), 0);
    }
    for (const field of spreadFields) {
      const values = hours.map(row => row[field]).filter(Number.isFinite).sort((a, b) => a - b);
      const mid = Math.floor(values.length / 2);
      day[field] = values.length === 0 ? null : values.length % 2
        ? values[mid] : (values[mid - 1] + values[mid]) / 2;
    }
    for (const [field, reduce] of [['min_trade_price', Math.min], ['max_trade_price', Math.max]]) {
      const values = hours.map(row => row[field]).filter(Number.isFinite);
      day[field] = values.length ? reduce(...values) : null;
    }
    return day;
  }).sort((a, b) => a.date.localeCompare(b.date) || a.instrument.localeCompare(b.instrument));
}
