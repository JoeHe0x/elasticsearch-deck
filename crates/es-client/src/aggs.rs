//! Aggregation results: reading the `aggregations` of a search response into a typed tree.
//!
//! The response does not say what kind each aggregation was (unless the request asked for
//! `typed_keys`), so the kind is recognised from the shape: a `buckets` member is a bucket
//! aggregation, a `value` member a single metric, a `values` member a percentile-like metric,
//! and a bare `doc_count` a single-bucket aggregation such as `filter`. An object that fits
//! none of these is skipped; the JSON view still shows it.

use serde_json::{Map, Value};

/// Sub-aggregations nest as deep as the request wrote them; a response is never trusted to stop.
const MAX_DEPTH: usize = 16;

/// Members of a bucket that describe the bucket itself rather than a sub-aggregation.
const BUCKET_FIELDS: &[&str] = &[
    "key",
    "key_as_string",
    "doc_count",
    "from",
    "to",
    "from_as_string",
    "to_as_string",
    "doc_count_error_upper_bound",
    "score",
    "bg_count",
];

/// One named aggregation of a response.
#[derive(Debug, Clone, PartialEq)]
pub struct Agg {
    pub name: String,
    /// The aggregation type (`terms`, `avg`, ...) when the request used `typed_keys`.
    pub type_name: Option<String>,
    pub body: AggBody,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AggBody {
    /// One number: `avg`, `sum`, `max`, `cardinality`, `value_count`, ... `None` when the
    /// metric had nothing to compute from.
    Value {
        value: Option<f64>,
        /// The formatted value ES also sends for dates and formatted numbers.
        text: Option<String>,
    },
    /// Several named numbers: `stats`, `extended_stats`, `percentiles`.
    Values(Vec<(String, f64)>),
    Buckets(Buckets),
    /// One bucket: `filter`, `nested`, `global`, `missing`, ...
    Single {
        doc_count: u64,
        subs: Vec<Agg>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Buckets {
    pub buckets: Vec<Bucket>,
    /// How the keys relate: a ranking (`terms`), an ordered scale (`histogram`) or time
    /// (`date_histogram`). It decides the default chart.
    pub order: Order,
    /// Documents of the buckets ES left out (`sum_other_doc_count` of `terms`).
    pub other: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Keys are labels; the buckets are ranked by size or by the request's `order`.
    Ranked,
    /// Keys are numbers on a scale.
    Scale,
    /// Keys are instants.
    Time,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    /// The key as text: `key_as_string` when ES sent one, otherwise the key itself.
    pub key: String,
    pub doc_count: u64,
    pub subs: Vec<Agg>,
}

impl Bucket {
    /// The number a sub-aggregation of this bucket reports, for charting by it instead of by
    /// the document count. Only a single-value metric has one.
    pub fn metric(&self, name: &str) -> Option<f64> {
        self.subs
            .iter()
            .find(|a| a.name == name)
            .and_then(|a| match a.body {
                AggBody::Value { value, .. } => value,
                _ => None,
            })
    }

    /// The bucket's sub-aggregations that are themselves buckets or single buckets, which a
    /// chart cannot draw next to the parent's own.
    pub fn nested(&self) -> impl Iterator<Item = &Agg> {
        self.subs
            .iter()
            .filter(|a| matches!(a.body, AggBody::Buckets(_) | AggBody::Single { .. }))
    }
}

/// The names of the single-value metrics inside `buckets`' sub-aggregations, in the order the
/// first bucket lists them. A chart can switch its measure between them and the count.
pub fn metric_names(buckets: &Buckets) -> Vec<String> {
    let Some(first) = buckets.buckets.iter().find(|b| !b.subs.is_empty()) else {
        return Vec::new();
    };
    first
        .subs
        .iter()
        .filter(|a| matches!(a.body, AggBody::Value { .. }))
        .map(|a| a.name.clone())
        .collect()
}

/// Reads `aggregations` from a search response; `None` when the body has none.
pub fn parse_aggs(body: &str) -> Option<Vec<Agg>> {
    let json: Value = serde_json::from_str(body).ok()?;
    let aggs = parse_map(json.get("aggregations")?.as_object()?, 0);
    (!aggs.is_empty()).then_some(aggs)
}

fn parse_map(map: &Map<String, Value>, depth: usize) -> Vec<Agg> {
    if depth > MAX_DEPTH {
        return Vec::new();
    }
    map.iter()
        .filter_map(|(key, value)| parse_agg(key, value.as_object()?, depth))
        .collect()
}

fn parse_agg(key: &str, obj: &Map<String, Value>, depth: usize) -> Option<Agg> {
    // `typed_keys` names an aggregation `type#name`.
    let (type_name, name) = match key.split_once('#') {
        Some((ty, name)) => (Some(ty.to_string()), name.to_string()),
        None => (None, key.to_string()),
    };
    let body = parse_body(obj, depth)?;
    Some(Agg {
        name,
        type_name,
        body,
    })
}

fn parse_body(obj: &Map<String, Value>, depth: usize) -> Option<AggBody> {
    if let Some(buckets) = obj.get("buckets") {
        return Some(AggBody::Buckets(parse_buckets(buckets, obj, depth)?));
    }
    if let Some(value) = obj.get("value").filter(|v| v.is_null() || v.is_number()) {
        return Some(AggBody::Value {
            value: value.as_f64(),
            text: obj
                .get("value_as_string")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    if let Some(values) = obj.get("values") {
        let list = match values {
            // `percentiles` keyed by percent.
            Value::Object(map) => map
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_f64()?)))
                .collect(),
            // `percentiles` with `keyed: false`.
            Value::Array(items) => items
                .iter()
                .filter_map(|item| {
                    Some((number_text(item.get("key")?)?, item.get("value")?.as_f64()?))
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        if !list.is_empty() {
            return Some(AggBody::Values(list));
        }
    }
    if let Some(count) = obj.get("doc_count").and_then(Value::as_u64) {
        return Some(AggBody::Single {
            doc_count: count,
            subs: subs_of(obj, depth),
        });
    }
    // `stats` and `extended_stats`: a flat object of numbers. Nested members such as the
    // `std_deviation_bounds` of `extended_stats` are left out.
    let numbers: Vec<(String, f64)> = obj
        .iter()
        .filter(|(k, _)| k.as_str() != "meta")
        .filter_map(|(k, v)| Some((k.clone(), v.as_f64()?)))
        .collect();
    (!numbers.is_empty()).then_some(AggBody::Values(numbers))
}

fn parse_buckets(list: &Value, parent: &Map<String, Value>, depth: usize) -> Option<Buckets> {
    // `keyed: true` turns the array into an object; the key is then the bucket's name.
    let items: Vec<(Option<&str>, &Map<String, Value>)> = match list {
        Value::Array(items) => items
            .iter()
            .filter_map(|b| Some((None, b.as_object()?)))
            .collect(),
        Value::Object(map) => map
            .iter()
            .filter_map(|(k, b)| Some((Some(k.as_str()), b.as_object()?)))
            .collect(),
        _ => return None,
    };
    let mut time = false;
    let mut scale = !items.is_empty();
    let mut buckets = Vec::with_capacity(items.len());
    for (name, obj) in items {
        let key_value = obj.get("key");
        let numeric = key_value.is_some_and(Value::is_number);
        scale &= numeric;
        time |= numeric && obj.get("key_as_string").is_some();
        let key = obj
            .get("key_as_string")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| key_value.and_then(number_text))
            .or_else(|| name.map(str::to_string))
            .unwrap_or_default();
        buckets.push(Bucket {
            key,
            doc_count: obj.get("doc_count").and_then(Value::as_u64).unwrap_or(0),
            subs: subs_of(obj, depth),
        });
    }
    Some(Buckets {
        buckets,
        order: if time {
            Order::Time
        } else if scale {
            Order::Scale
        } else {
            Order::Ranked
        },
        other: parent
            .get("sum_other_doc_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

fn subs_of(obj: &Map<String, Value>, depth: usize) -> Vec<Agg> {
    let subs: Map<String, Value> = obj
        .iter()
        .filter(|(k, _)| k.as_str() != "meta" && !BUCKET_FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    parse_map(&subs, depth + 1)
}

/// A key as text: strings as they are, whole numbers without a fraction, `composite` keys as
/// their parts joined.
fn number_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        }),
        Value::Object(parts) => Some(
            parts
                .values()
                .filter_map(number_text)
                .collect::<Vec<_>>()
                .join(" · "),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Vec<Agg> {
        parse_aggs(json).expect("aggregations")
    }

    #[test]
    fn a_response_without_aggregations_has_none() {
        assert!(parse_aggs(r#"{"hits":{"hits":[]}}"#).is_none());
        assert!(parse_aggs(r#"{"aggregations":{}}"#).is_none());
        assert!(parse_aggs("not json").is_none());
    }

    #[test]
    fn metrics_are_recognised_by_shape() {
        let aggs = parse(
            r#"{"aggregations":{
              "avg_price":{"value":12.5},
              "empty":{"value":null},
              "first":{"value":1.7e12,"value_as_string":"2023-11-14"},
              "stats":{"count":3,"min":1.0,"max":9.0,"avg":4.0,"sum":12.0},
              "pct":{"values":{"50.0":3.0,"99.0":8.5}}
            }}"#,
        );
        assert_eq!(aggs.len(), 5);
        assert_eq!(
            aggs[0].body,
            AggBody::Value {
                value: Some(12.5),
                text: None
            }
        );
        assert_eq!(
            aggs[1].body,
            AggBody::Value {
                value: None,
                text: None
            }
        );
        assert!(matches!(
            &aggs[2].body,
            AggBody::Value { text: Some(t), .. } if t == "2023-11-14"
        ));
        assert!(matches!(&aggs[3].body, AggBody::Values(v) if v.len() == 5 && v[0].0 == "count"));
        assert!(matches!(&aggs[4].body, AggBody::Values(v) if v[1] == ("99.0".into(), 8.5)));
    }

    #[test]
    fn terms_buckets_are_ranked_and_carry_their_sub_aggregations() {
        let aggs = parse(
            r#"{"aggregations":{"by_tag":{
              "doc_count_error_upper_bound":0,"sum_other_doc_count":7,
              "buckets":[
                {"key":"a","doc_count":10,"avg_price":{"value":2.0},
                 "by_day":{"buckets":[{"key":1,"doc_count":4}]}},
                {"key":"b","doc_count":5,"avg_price":{"value":4.0}}]}}}"#,
        );
        let AggBody::Buckets(b) = &aggs[0].body else {
            panic!("buckets")
        };
        assert_eq!(b.order, Order::Ranked);
        assert_eq!(b.other, 7);
        assert_eq!(b.buckets[0].key, "a");
        assert_eq!(b.buckets[0].metric("avg_price"), Some(2.0));
        assert_eq!(b.buckets[0].nested().count(), 1);
        assert_eq!(metric_names(b), ["avg_price"]);
    }

    #[test]
    fn date_histogram_keys_are_time_and_histogram_keys_a_scale() {
        let time = parse(
            r#"{"aggregations":{"per_day":{"buckets":[
              {"key_as_string":"2024-01-01","key":1704067200000,"doc_count":3},
              {"key_as_string":"2024-01-02","key":1704153600000,"doc_count":5}]}}}"#,
        );
        let scale = parse(
            r#"{"aggregations":{"price":{"buckets":[
              {"key":0.0,"doc_count":3},{"key":50.0,"doc_count":5}]}}}"#,
        );
        let order = |aggs: &[Agg]| match &aggs[0].body {
            AggBody::Buckets(b) => (b.order, b.buckets[0].key.clone()),
            _ => panic!("buckets"),
        };
        assert_eq!(order(&time), (Order::Time, "2024-01-01".into()));
        assert_eq!(order(&scale), (Order::Scale, "0".into()));
    }

    #[test]
    fn keyed_and_composite_buckets_and_typed_keys() {
        let aggs = parse(
            r#"{"aggregations":{
              "terms#t":{"buckets":{"x":{"doc_count":1},"y":{"doc_count":2}}},
              "composite#c":{"buckets":[{"key":{"a":"p","b":2},"doc_count":9}]},
              "filter#f":{"doc_count":4,"avg#m":{"value":1.0}}
            }}"#,
        );
        assert_eq!(aggs[0].name, "t");
        assert_eq!(aggs[0].type_name.as_deref(), Some("terms"));
        let AggBody::Buckets(keyed) = &aggs[0].body else {
            panic!("buckets")
        };
        assert_eq!(keyed.buckets[1].key, "y");
        let AggBody::Buckets(composite) = &aggs[1].body else {
            panic!("buckets")
        };
        assert_eq!(composite.buckets[0].key, "p · 2");
        let AggBody::Single { doc_count, subs } = &aggs[2].body else {
            panic!("single")
        };
        assert_eq!((*doc_count, subs.len()), (4, 1));
    }

    #[test]
    fn nesting_is_bounded() {
        let mut json = String::from(r#"{"aggregations":{"#);
        for _ in 0..40 {
            json.push_str(r#""a":{"doc_count":1,"#);
        }
        json.push_str(r#""b":{"value":1}"#);
        for _ in 0..40 {
            json.push('}');
        }
        json.push_str("}}");
        // Must return, however deep the response goes.
        assert!(parse_aggs(&json).is_some());
    }
}
