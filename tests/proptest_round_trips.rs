//! Property-based round-trip tests: serialize → parse → re-serialize byte-stable
//! for arbitrary request and response payloads. Catches edge cases manual
//! fixtures miss (escaped strings, numeric extremes, unicode, deep nesting).

use mapepire::protocol::{QueryMetaData, QueryResult, Request, Response};
use pretty_assertions::assert_eq;
use proptest::prelude::*;

/// Generator for caller-supplied correlation ids — restrict to a charset
/// that's wire-safe (alphanumeric + dash). Real callers use whatever the
/// `IdAllocator` produces, which is hex + dash + digits.
fn id() -> impl Strategy<Value = String> {
    "[a-z0-9-]{1,16}"
}

/// Cover all finite bit patterns, including subnormals and signed zero.
/// Do not pre-screen candidates by round-tripping them through the parser.
fn finite_f64() -> impl Strategy<Value = f64> {
    any::<u64>()
        .prop_map(f64::from_bits)
        .prop_filter("JSON numbers must be finite", |f| f.is_finite())
}

/// Generator for arbitrary JSON scalar values used in SQL parameter vectors.
fn json_value() -> impl Strategy<Value = serde_json::Value> {
    prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::Bool),
        any::<i64>().prop_map(|n| serde_json::json!(n)),
        finite_f64().prop_map(|n| serde_json::json!(n)),
        ".*".prop_map(serde_json::Value::String),
    ]
}

/// Generator for arbitrary `Request::Sql`. Covers the most parameter-heavy
/// variant; structural round-tripping for the others is implicit because
/// they share the same serde derives and tag-based discrimination.
fn arb_sql_request() -> impl Strategy<Value = Request> {
    (
        id(),
        ".*",
        any::<Option<u32>>(),
        prop::option::of(prop::collection::vec(json_value(), 0..6)),
    )
        .prop_map(|(id, sql, rows, parameters)| Request::Sql {
            id,
            sql,
            rows,
            parameters,
            terse: None,
        })
}

/// Generator for an arbitrary `QueryResult` body — the largest server-emitted
/// shape. Exercise the full response frame with empty metadata and rows.
fn arb_query_result() -> impl Strategy<Value = QueryResult> {
    (
        id(),
        any::<bool>(),
        any::<bool>(),
        any::<i64>(),
        prop::option::of(id()),
        any::<bool>(),
        finite_f64(),
    )
        .prop_map(
            |(id, success, has_results, update_count, cont_id, is_done, execution_time)| {
                QueryResult {
                    id,
                    success,
                    has_results,
                    update_count,
                    cont_id,
                    is_done,
                    metadata: QueryMetaData::default(),
                    data: vec![],
                    execution_time,
                    error: None,
                    sqlcode: None,
                    sqlstate: None,
                    parameter_count: None,
                    output_parms: vec![],
                }
            },
        )
}

/// Live responses pass through a JSON value before the dispatcher decodes
/// the response body. Check typed timing metadata and dynamic row data alike.
#[test]
fn test_decode_live_query_result_preserves_finite_float_bits() {
    for value in [
        -0.0,
        0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        14.0_f64.sqrt(),
        9_007_199_254_740_991.0,
        f64::MAX,
    ] {
        let frame = serde_json::json!({
            "id": "timed",
            "success": true,
            "has_results": true,
            "execution_time": value,
            "data": [{"MEASUREMENT": value}]
        });
        let bytes = serde_json::to_vec(&frame).unwrap();
        let Response::QueryResult(result) = serde_json::from_slice(&bytes).unwrap() else {
            panic!("expected a query result");
        };
        assert_eq!(result.execution_time.to_bits(), value.to_bits());
        let measurement = result.data[0]["MEASUREMENT"].as_f64().unwrap();
        assert_eq!(measurement.to_bits(), value.to_bits());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn sql_request_round_trips(r in arb_sql_request()) {
        let serialized = serde_json::to_vec(&r).unwrap();
        let back: Request = serde_json::from_slice(&serialized).unwrap();
        // Serialized form must be byte-stable across one round trip.
        let reserialized = serde_json::to_vec(&back).unwrap();
        prop_assert_eq!(serialized, reserialized);
    }

    #[test]
    fn query_result_round_trips(q in arb_query_result()) {
        let bits = q.execution_time.to_bits();
        let r = Response::QueryResult(q);
        let serialized = serde_json::to_vec(&r).unwrap();
        let back: Response = serde_json::from_slice(&serialized).unwrap();
        prop_assert!(matches!(&back, Response::QueryResult(result) if result.execution_time.to_bits() == bits));
        let reserialized = serde_json::to_vec(&back).unwrap();
        prop_assert_eq!(serialized, reserialized);
    }
}
