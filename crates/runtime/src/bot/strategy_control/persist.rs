//! Opt-in only. The settings file is also the next startup's input.
use monte_core::{ActorId, strategy_telemetry::QuoterSettings};
use std::{collections::BTreeMap, fs, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub(super) fn replace(path: &Path, id: &ActorId, settings: QuoterSettings) -> Result<(), String> {
    let mut all: BTreeMap<ActorId, QuoterSettings> =
        serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let prior = all
        .get_mut(id)
        .ok_or("actor missing from persistent quote settings")?;
    if prior.tuning.and_then(|t| t.aster_guard).is_some()
        && settings.tuning.and_then(|t| t.aster_guard).is_none()
    {
        return Err("missing Aster guard settings, reload the viewer".into());
    }
    *prior = settings;
    let bytes = serde_json::to_vec_pretty(&all).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        monte_core::wall_timestamp_ns()
    ));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|e| e.to_string())?;
    if let Err(e) = f
        .write_all(&bytes)
        .and_then(|_| f.sync_all())
        .and_then(|_| fs::rename(&tmp, path))
    {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

#[test]
fn update_one_actor_without_changing_others() {
    let path = std::env::temp_dir().join(format!(
        "quote-{}-{}.json",
        std::process::id(),
        monte_core::wall_timestamp_ns()
    ));
    let q:QuoterSettings=serde_json::from_str(r#"{"half_spread_bps":5,"order_notional_limit":6,"max_position_notional":500,"fair_mid_offset_bps":0}"#).unwrap();
    let a = ActorId::from("Quoter:a");
    let b = ActorId::from("Quoter:b");
    fs::write(
        &path,
        serde_json::to_vec(&BTreeMap::from([(a.clone(), q), (b.clone(), q)])).unwrap(),
    )
    .unwrap();
    let mut next = q;
    next.half_spread_bps = 6.;
    replace(&path, &a, next).unwrap();
    assert!(replace(&path, &ActorId::from("Quoter:c"), next).is_err());
    let actual: BTreeMap<ActorId, QuoterSettings> =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(actual[&a], next);
    assert_eq!(actual[&b], q);
    fs::remove_file(path).unwrap();
}
