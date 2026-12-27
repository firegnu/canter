use serde_json::Value;

// Exercise the public JSONL spelling without deserializing through the protocol.
pub fn read(directory: std::path::PathBuf) -> Vec<Value> {
    std::fs::read_to_string(directory.join("events.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

pub fn items<'a, const N: usize>(events: &'a [Value], kind: &str) -> [&'a Value; N] {
    let rows: Vec<_> = events
        .iter()
        .filter(|e| {
            (e["type"] == "item.started" || e["type"] == "item.completed")
                && e["item"]["type"] == kind
        })
        .collect();
    assert_eq!(rows.len(), N, "unexpected number of {kind} events");
    for row in &rows {
        assert!(row["item"]["id"].is_string());
        assert!(row["turnId"].is_string());
        assert!(row["timestamp"].is_i64());
    }
    rows.try_into().unwrap()
}
