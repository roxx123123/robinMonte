use apache_avro::{Reader, types::Value};
use std::{collections::HashMap, fs::File};

fn field<'a>(value: &'a Value, key: &str) -> &'a Value {
    match value {
        Value::Union(_, value) => field(value, key),
        Value::Record(fields) => fields.iter().find(|(name, _)| name == key).map(|(_, v)| v).unwrap_or(&Value::Null),
        _ => &Value::Null,
    }
}
fn label(value: &Value) -> &str {
    match value { Value::Enum(_, label) | Value::String(label) => label, _ => "" }
}
fn long(value: &Value) -> i64 {
    match value { Value::Long(value) => *value, _ => 0 }
}
fn qty(v: &Value) -> i64 {
    match v { Value::Double(v) => (v * 1_000_000.0).round() as i64, _ => 0 }
}
fn array(v: &Value) -> &[Value] {
    match v { Value::Array(v) => v, _ => &[] }
}
fn main() {
    let mut book = HashMap::<(bool, i64), i64>::new();
    let mut drops = HashMap::<(bool, i64, i64), Vec<i64>>::new();
    let mut trades = Vec::new();
    let (mut first, mut last) = (0, 0);
    let mut lags = Vec::new();
    let (mut newer_book, mut previous_book) = (0, 0);
    for path in std::env::args().skip(1) {
        for record in Reader::new(File::open(path).unwrap()).unwrap() {
            let record = record.unwrap();
            let received = long(field(&record, "receivedTimestampNs"));
            let timestamp = long(field(&record, "timestampNs"));
            if received > 0 && first == 0 { first = received; }
            last = last.max(received);
            let payload = field(&record, "payload");
            match label(field(&record, "eventType")) {
                "Snapshot" => {
                    book.clear();
                    for (name, buy) in [("bids", true), ("asks", false)] {
                        for row in array(field(payload, name)) {
                            book.insert((buy, qty(field(row, "price"))), qty(field(row, "size")));
                        }
                    }
                }
                "L2Update" => {
                    previous_book = timestamp;
                    for row in array(field(payload, "changes")) {
                        let key = (label(field(row, "side")).eq_ignore_ascii_case("buy"), qty(field(row, "price")));
                        let new_size = qty(field(row, "size"));
                        if let Some(old_size) = book.insert(key, new_size)
                            && new_size < old_size {
                            drops.entry((key.0, key.1, old_size - new_size)).or_default().push(received);
                        }
                    }
                }
                "Trade" => {
                    if previous_book > timestamp { newer_book += 1; }
                    trades.push(((!label(field(payload, "side")).eq_ignore_ascii_case("buy"),
                                  qty(field(payload, "price")), qty(field(payload, "size"))), received));
                }
                _ => (),
            }
        }
    }
    for (key, ts) in &trades {
        if let Some(candidates) = drops.get(key) {
            let mut nearby = candidates.iter().map(|candidate| *ts - candidate)
                .filter(|diff| diff.abs() <= 500_000_000);
            if let Some(found) = nearby.next() && nearby.next().is_none() {
                lags.push(found);
            }
        }
    }
    lags.sort_unstable();
    let book_first = lags.iter().copied().filter(|lag| *lag > 0).collect::<Vec<_>>();
    let quantile = |data: &[i64], pct: usize| data.get(data.len().saturating_sub(1) * pct / 100).map(|v| v / 1_000_000);
    println!("span_seconds={} trades={} trades_after_newer_book={} unique_exact_matches={} book_first={} trade_first={} book_first_p50_ms={:?} book_first_p99_ms={:?} max_ms={:?}",
        (last - first) / 1_000_000_000, trades.len(), newer_book, lags.len(), book_first.len(),
        lags.iter().filter(|lag| **lag < 0).count(), quantile(&book_first, 50), quantile(&book_first, 99), quantile(&book_first, 100));
}
