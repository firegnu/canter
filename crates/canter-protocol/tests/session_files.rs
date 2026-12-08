use canter_protocol::InfoResponse;
use serde_json::json;

#[test]
fn upload_limit_round_trips_and_old_info_can_omit_it() {
    let old = json!({"serverVersion": "old", "protocolVersion": 1, "sessions": []});
    let round_trip = |value| {
        serde_json::to_value(serde_json::from_value::<InfoResponse>(value).unwrap()).unwrap()
    };
    assert_eq!(round_trip(old.clone()), old);
    let mut current = old;
    current["limits"] = json!({"uploadMaxBytes": 104857600});
    assert_eq!(round_trip(current.clone()), current);
}
