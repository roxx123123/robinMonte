use crate::filter::EventTypeFilter;
use monte_market_data::recorder_common::env_var_any;
use anyhow::{Context, Result, anyhow, bail};
use chrono::{NaiveDate, NaiveTime, FixedOffset, TimeZone};
use std::path::PathBuf;

#[derive(Debug)]
pub(crate) struct Args {
    pub(crate) instrument: String,
    pub(crate) date: NaiveDate,
    pub(crate) start_time: (NaiveTime, FixedOffset),
    pub(crate) stop_time: (NaiveTime, FixedOffset),
    pub(crate) event_filter: EventTypeFilter,
    pub(crate) market_data_root: PathBuf,
    pub(crate) native_bbo: bool,
}

impl Args {
    pub(crate) fn parse<I>(mut args: I) -> Result<Self>
    where
        I: Iterator<Item = String>,
    {
        let mut instrument = None;
        let mut date = None;
        let mut start_time = None;
        let mut stop_time = None;
        let mut event_filter = EventTypeFilter::empty();
        let mut saw_event_type = false;
        let mut market_data_root = None;
        let mut native_bbo = false;

        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--instrument" => instrument = Some(required_arg(&mut args, "--instrument")?),
                "--native-bbo" => native_bbo = true,
                "--date" => {
                    let value = required_arg(&mut args, "--date")?;
                    date = Some(
                        NaiveDate::parse_from_str(&value, "%Y-%m-%d").with_context(|| {
                            format!("invalid --date {value}; expected YYYY-MM-DD")
                        })?,
                    );
                }
                "--start-time" => {
                    start_time = Some(parse_time(&required_arg(&mut args, "--start-time")?)?);
                }
                "--stop-time" => {
                    stop_time = Some(parse_time(&required_arg(&mut args, "--stop-time")?)?);
                }
                "--type" => {
                    saw_event_type = true;
                    let value = required_arg(&mut args, "--type")?;
                    event_filter.add_arg(&value)?;
                }
                "--market-data-root" => {
                    market_data_root = Some(PathBuf::from(required_arg(
                        &mut args,
                        "--market-data-root",
                    )?));
                }
                "--help" | "-h" => {
                    print_usage();
                    std::process::exit(0);
                }
                other => bail!("unknown argument {other}"),
            }
        }

        let market_data_root = market_data_root
            .or_else(|| env_var_any(&["MARKET_DATA_ROOT", "DATA_DIR"]).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("data"));

        Ok(Self {
            instrument: instrument.context("--instrument is required")?,
            date: date.context("--date is required")?,
            start_time: start_time.context("--start-time is required")?,
            stop_time: stop_time.context("--stop-time is required")?,
            event_filter: if saw_event_type {
                event_filter
            } else {
                EventTypeFilter::all()
            },
            market_data_root,
            native_bbo,
        })
    }

    pub(crate) fn start_stop_ns(&self) -> Result<(i64, i64)> {
        let start_ns = timestamp_ns(self.date, self.start_time)?;
        let stop_ns = timestamp_ns(self.date, self.stop_time)?;
        if start_ns >= stop_ns {
            bail!(
                "--start-time must be earlier than --stop-time on {}",
                self.date
            );
        }
        Ok((start_ns, stop_ns))
    }
}

fn print_usage() {
    eprintln!(
        "usage: feed_replay --instrument EXCHANGE.SYMBOL --date YYYY-MM-DD --start-time HH:MM[:SS[.frac]] --stop-time HH:MM[:SS[.frac]] [--native-bbo] [--type trade|trades|bbo|bbo_quantity|bbo_price|all]... [--market-data-root PATH]"
    );
    eprintln!("  Times default to UTC+8. Append Z for UTC.");
    eprintln!("  --native-bbo reads the separate Aster or Binance USD-M one-level archive.");
    eprintln!();
    eprintln!("book output:");
    eprintln!("  Prints the Feed-owned bid and ask books after each matching update.");
    eprintln!();
    eprintln!("event type filters:");
    eprintln!("  --type can be repeated, and each value may be comma-separated.");
    eprintln!("  If no --type is provided, feed_replay prints all updates.");
    eprintln!("  If multiple filters are provided, an update is printed if it matches any filter.");
    eprintln!("  trade, trades     print trade updates.");
    eprintln!(
        "  bbo, bbo_quantity print updates where best bid/ask price or aggregate quantity changes."
    );
    eprintln!("  bbo_price         print updates where best bid/ask price changes.");
    eprintln!("  all               print every update in the requested time range.");
}

fn required_arg<I>(args: &mut I, flag: &str) -> Result<String>
where
    I: Iterator<Item = String>,
{
    args.next()
        .ok_or_else(|| anyhow!("{flag} requires a value"))
}

fn parse_time(value: &str) -> Result<(NaiveTime, FixedOffset)> {
    let (normalized, hours) = value.strip_suffix('Z').map_or((value.trim_end_matches("+08:00"), 8), |utc| (utc, 0));
    NaiveTime::parse_from_str(normalized, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(normalized, "%H:%M"))
        .map(|time| (time, FixedOffset::east_opt(hours * 3600).unwrap()))
        .with_context(|| format!("invalid time {value}; expected HH:MM or HH:MM:SS[.frac] (default UTC+8, Z for UTC)"))
}

fn timestamp_ns(date: NaiveDate, (time, zone): (NaiveTime, FixedOffset)) -> Result<i64> {
    let dt = zone.from_local_datetime(&date.and_time(time)).unwrap();
    dt.timestamp_nanos_opt()
        .ok_or_else(|| anyhow!("timestamp out of range for {date} {time} {zone}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(extra: &[&str]) -> Args {
        let mut args = vec![
            "--instrument",
            "KURU1.MONUSDC",
            "--date",
            "2026-05-26",
            "--start-time",
            "00:00:00",
            "--stop-time",
            "00:01:00",
        ];
        args.extend_from_slice(extra);
        Args::parse(args.into_iter().map(str::to_owned)).unwrap()
    }

    #[test]
    fn args_accept_repeated_and_comma_separated_event_type_filters() {
        let args = parse_args(&["--type", "trade,bbo", "--type", "bbo_price"]);

        assert_eq!(
            args.event_filter,
            EventTypeFilter {
                all: false,
                trade: true,
                bbo_quantity: true,
                bbo_price: true,
            }
        );
    }
}
