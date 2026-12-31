use std::{collections::BTreeMap, fmt};

use serde::{
    de::{self, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::value::RawValue;

use super::{affinity::WireProtocol, ProbeError};

const FIELDS: &[&str] = &[
    "case_id",
    "run_id",
    "code_ref",
    "artifact_sha256",
    "schema_sha256",
    "platform",
    "arch",
    "os_build",
    "route_ref",
    "source",
    "outcome",
    "counts",
    "reason_code",
];
const ROUTE_FIELDS: &[&str] = &["provider_id", "model_id", "protocol", "alias"];
const COUNT_FIELDS: &[&str] = &[
    "logical_turns",
    "upstream_requests",
    "input_tokens",
    "output_tokens",
    "cost_microusd",
];
const MAX_COUNT: u64 = 9_007_199_254_740_991;

macro_rules! wire_labels {
    ($vis:vis enum $name:ident, $error:ident, { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Serialize)]
        $vis enum $name {
            $(#[serde(rename = $label)] $variant),+
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let invalid = || de::Error::custom(ProbeError::$error.code());
                match String::deserialize(deserializer).map_err(|_| invalid())?.as_str() {
                    $($label => Ok(Self::$variant),)+
                    _ => Err(invalid()),
                }
            }
        }
    };
}

wire_labels!(pub enum EvidenceSource, EvidenceSource, {
    Synthetic => "synthetic",
    RealBinary => "real_binary",
    RealCrate => "real_crate",
    LiveModel => "live_model",
});
wire_labels!(pub enum Outcome, EvidenceOutcome, {
    Pass => "PASS",
    Fail => "FAIL",
    Blocked => "BLOCKED",
    NotRun => "NOT_RUN",
});
wire_labels!(enum ReasonCode, EvidenceReason, {
    Ok => "ok",
    AssertionFailed => "assertion_failed",
    AuthorizationMissing => "authorization_missing",
    BinaryUnavailable => "binary_unavailable",
    NotRun => "not_run",
});

#[derive(Clone, Debug, Serialize)]
pub struct Evidence {
    case_id: String,
    run_id: String,
    code_ref: String,
    artifact_sha256: Option<String>,
    schema_sha256: Option<String>,
    platform: String,
    arch: String,
    os_build: String,
    route_ref: Option<RouteRef>,
    source: EvidenceSource,
    outcome: Outcome,
    counts: Counts,
    reason_code: ReasonCode,
}

impl Evidence {
    pub(crate) fn from_json(input: &str) -> Result<Self, ProbeError> {
        let raw: &RawValue = serde_json::from_str(input).map_err(|_| ProbeError::EvidenceJson)?;
        Self::from_raw(raw)
    }

    fn from_raw(raw: &RawValue) -> Result<Self, ProbeError> {
        use ProbeError::*;

        let fields = RawFields::from_raw(raw, FIELDS, EvidenceFields)?;
        let case_id: String = fields.parse("case_id", EvidenceIdentity)?;
        let run_id: String = fields.parse("run_id", EvidenceIdentity)?;
        let os_build: String = fields.parse("os_build", EvidenceIdentity)?;
        let code_ref: String = fields.parse("code_ref", EvidenceIdentity)?;
        if !is_id(&case_id) || !is_id(&run_id) || !is_id(&os_build) || !is_hash(&code_ref, 40) {
            return Err(EvidenceIdentity);
        }

        let artifact_sha256: Option<String> = fields.parse("artifact_sha256", EvidenceHash)?;
        let schema_sha256: Option<String> = fields.parse("schema_sha256", EvidenceHash)?;
        if [&artifact_sha256, &schema_sha256]
            .into_iter()
            .flatten()
            .any(|s| !is_hash(s, 64))
        {
            return Err(EvidenceHash);
        }

        let platform: String = fields.parse("platform", EvidenceTarget)?;
        let arch: String = fields.parse("arch", EvidenceTarget)?;
        if !matches!(
            (platform.as_str(), arch.as_str()),
            ("darwin", "arm64" | "x64") | ("win32", "x64")
        ) {
            return Err(EvidenceTarget);
        }

        let source = fields.parse("source", EvidenceSource)?;
        let outcome = fields.parse("outcome", EvidenceOutcome)?;
        let reason_code = fields.parse("reason_code", EvidenceReason)?;
        let (route_ref, duplicate_route) = if fields.raw("route_ref").get() == "null" {
            (None, false)
        } else {
            let route = RawFields::from_raw(fields.raw("route_ref"), ROUTE_FIELDS, EvidenceRoute)?;
            (Some(RouteRef::from_fields(&route)?), route.duplicate)
        };

        let count_fields = RawFields::from_raw(fields.raw("counts"), COUNT_FIELDS, EvidenceCounts)?;
        let counts = Counts::from_fields(&count_fields)?;
        if fields.duplicate || duplicate_route || count_fields.duplicate {
            return Err(EvidenceJson);
        }

        Ok(Self {
            case_id,
            run_id,
            code_ref,
            artifact_sha256,
            schema_sha256,
            platform,
            arch,
            os_build,
            route_ref,
            source,
            outcome,
            counts,
            reason_code,
        })
    }
}

impl<'de> Deserialize<'de> for Evidence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 只借用原始 JSON 文本，拒绝从可能已舍入的 Value 反序列化。
        let raw = <&RawValue>::deserialize(deserializer)
            .map_err(|_| de::Error::custom(ProbeError::EvidenceJson.code()))?;
        Self::from_raw(raw).map_err(|error| de::Error::custom(error.code()))
    }
}

#[derive(Clone, Debug, Serialize)]
struct RouteRef {
    provider_id: String,
    model_id: String,
    protocol: WireProtocol,
    alias: String,
}

impl RouteRef {
    fn from_fields(fields: &RawFields<'_>) -> Result<Self, ProbeError> {
        let error = ProbeError::EvidenceRoute;
        let provider_id: String = fields.parse("provider_id", error)?;
        let model_id: String = fields.parse("model_id", error)?;
        let alias: String = fields.parse("alias", error)?;
        if !is_id(&provider_id)
            || !is_model_id(&model_id)
            || !is_alias(&alias)
            || !fields.raw("protocol").get().starts_with('"')
        {
            return Err(error);
        }
        let protocol = fields.parse("protocol", error)?;
        Ok(Self {
            provider_id,
            model_id,
            protocol,
            alias,
        })
    }
}

#[derive(Clone, Debug, Serialize)]
struct Counts {
    logical_turns: Option<u64>,
    upstream_requests: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_microusd: Option<u64>,
}

impl Counts {
    fn from_fields(fields: &RawFields<'_>) -> Result<Self, ProbeError> {
        let count = |name| {
            let token = fields.raw(name).get();
            if token == "null" {
                return Ok(None);
            }
            exact_count(token)
                .map(Some)
                .ok_or(ProbeError::EvidenceCounts)
        };
        Ok(Self {
            logical_turns: count("logical_turns")?,
            upstream_requests: count("upstream_requests")?,
            input_tokens: count("input_tokens")?,
            output_tokens: count("output_tokens")?,
            cost_microusd: count("cost_microusd")?,
        })
    }
}

fn is_hash(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn is_id(value: &str) -> bool {
    is_token(value, 96, |b| b.is_ascii_alphanumeric(), b"_.-")
}

/// Task 4C R5：Evidence `run_id` 的同一形状校验（授权入口在发送前校验
/// 显式指定的 run id，避免运行时随机生成或形状漂移）。
pub fn is_valid_run_id(value: &str) -> bool {
    is_id(value)
}

fn is_model_id(value: &str) -> bool {
    is_token(value, 200, |b| b.is_ascii_alphanumeric(), b"_.:/-")
        && !matches!(value.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':', ..])
        && value
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
}

fn is_alias(value: &str) -> bool {
    value.strip_prefix("kaya/").is_some_and(|suffix| {
        is_token(
            suffix,
            96,
            |b| b.is_ascii_lowercase() || b.is_ascii_digit(),
            b"_-",
        )
    })
}

fn is_token(value: &str, max_len: usize, alnum: impl Fn(u8) -> bool, extra: &[u8]) -> bool {
    let mut bytes = value.bytes();
    value.len() <= max_len
        && bytes.next().is_some_and(&alnum)
        && bytes.all(|b| alnum(b) || extra.contains(&b))
}

fn exact_count(token: &str) -> Option<u64> {
    // RawValue 已校验 JSON 数字语法。用小数点位置判断整数，不展开指数。
    let unsigned = token.strip_prefix('-').unwrap_or(token);
    if !unsigned.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = whole
        .bytes()
        .chain(fraction.bytes())
        .skip_while(|b| *b == b'0');
    let length = digits.clone().count();
    if length == 0 {
        return Some(0);
    }
    if token.starts_with('-') {
        return None;
    }

    let integer_len = isize::try_from(length)
        .ok()?
        .checked_sub(isize::try_from(fraction.len()).ok()?)?
        .checked_add(exponent.parse::<isize>().ok()?)?;
    let integer_len = usize::try_from(integer_len).ok()?;
    if !(1..=(MAX_COUNT.ilog10() + 1) as usize).contains(&integer_len) {
        return None;
    }

    let mut result = 0_u64;
    for (i, digit) in digits.enumerate() {
        if i < integer_len {
            result = result * 10 + u64::from(digit - b'0');
        } else if digit != b'0' {
            return None;
        }
    }
    for _ in length..integer_len {
        result *= 10;
    }
    (result <= MAX_COUNT).then_some(result)
}

struct RawFields<'a> {
    fields: BTreeMap<String, &'a RawValue>,
    duplicate: bool,
}

impl<'a> RawFields<'a> {
    fn from_raw(raw: &'a RawValue, keys: &[&str], error: ProbeError) -> Result<Self, ProbeError> {
        let object: Self = serde_json::from_str(raw.get()).map_err(|_| error)?;
        if object.fields.len() == keys.len()
            && keys.iter().all(|key| object.fields.contains_key(*key))
        {
            Ok(object)
        } else {
            Err(error)
        }
    }

    fn raw(&self, key: &str) -> &'a RawValue {
        self.fields[key]
    }

    fn parse<T: Deserialize<'a>>(&self, key: &str, error: ProbeError) -> Result<T, ProbeError> {
        serde_json::from_str(self.raw(key).get()).map_err(|_| error)
    }
}

impl<'de> Deserialize<'de> for RawFields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = RawFields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an evidence object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                let mut duplicate = false;
                while let Some((key, value)) = map.next_entry()? {
                    duplicate |= fields.insert(key, value).is_some();
                }
                Ok(RawFields { fields, duplicate })
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn fixture() -> Value {
        json!({
            "case_id": "tool_roundtrip", "run_id": "run-01", "code_ref": "a".repeat(40),
            "artifact_sha256": "b".repeat(64), "schema_sha256": "c".repeat(64),
            "platform": "darwin", "arch": "arm64", "os_build": "25A123",
            "route_ref": {
                "provider_id": "p_fixture", "model_id": "vendor/model.v2:free",
                "protocol": "responses", "alias": "kaya/fixture"
            },
            "source": "synthetic", "outcome": "PASS", "reason_code": "ok",
            "counts": {
                "logical_turns": 0, "upstream_requests": 0, "input_tokens": 1,
                "output_tokens": 0, "cost_microusd": null
            }
        })
    }

    fn check_error(input: &str, code: &str) {
        assert_eq!(
            Evidence::from_json(input)
                .err()
                .as_ref()
                .map(ProbeError::code),
            Some(code)
        );
    }

    #[test]
    fn evidence_serializes_as_the_r2_wire_record() {
        let fixture = fixture();
        let evidence: Evidence = serde_json::from_str(&fixture.to_string()).unwrap();
        let serialized = serde_json::to_string(&evidence).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&serialized).unwrap(), fixture);
        assert!(Evidence::from_json(&serialized).is_ok());
    }

    #[test]
    fn evidence_rejects_unknown_fields_at_all_levels() {
        for (section, code) in [
            ("", "evidence_fields"),
            ("route_ref", "evidence_route"),
            ("counts", "evidence_counts"),
        ] {
            let mut value = fixture();
            let object = if section.is_empty() {
                &mut value
            } else {
                &mut value[section]
            };
            object["synthetic_extra"] = json!("synthetic_payload");
            let input = value.to_string();
            let serde_error = serde_json::from_str::<Evidence>(&input)
                .err()
                .expect("unexpected acceptance")
                .to_string();
            assert!(serde_error.starts_with(code));
            assert!(!serde_error.contains("synthetic_"));
            check_error(&input, code);
        }
    }

    #[test]
    fn evidence_requires_the_raw_number_lexemes_for_serde_input() {
        let mut value = fixture();
        value["counts"]["input_tokens"] = json!("COUNT_TOKEN");
        let input = value
            .to_string()
            .replace("\"COUNT_TOKEN\"", "1.0000000000000001");
        let already_rounded: Value = serde_json::from_str(&input).unwrap();
        assert_eq!(
            already_rounded["counts"]["input_tokens"].as_f64(),
            Some(1.0)
        );
        assert!(serde_json::from_value::<Evidence>(already_rounded).is_err());
    }

    #[test]
    fn evidence_rejects_nonobject_shapes_and_nonstring_labels() {
        check_error("[]", "evidence_fields");
        for (key, value, code) in [
            ("counts", json!([0, 0, 1, 0, null]), "evidence_counts"),
            (
                "route_ref",
                json!(["p_fixture", "model", "responses", "kaya/fixture"]),
                "evidence_route",
            ),
            ("source", json!({"synthetic": null}), "evidence_source"),
            ("outcome", json!({"PASS": null}), "evidence_outcome"),
            ("reason_code", json!({"ok": null}), "evidence_reason"),
        ] {
            let mut fixture = fixture();
            fixture[key] = value;
            check_error(&fixture.to_string(), code);
        }
        let mut fixture = fixture();
        fixture["route_ref"]["protocol"] = json!({"responses": null});
        check_error(&fixture.to_string(), "evidence_route");
    }

    #[test]
    fn evidence_requires_nullable_metadata_and_counts_to_be_present() {
        for key in ["artifact_sha256", "schema_sha256", "route_ref"] {
            let mut value = fixture();
            value[key] = Value::Null;
            let evidence = Evidence::from_json(&value.to_string()).unwrap();
            assert_eq!(serde_json::to_value(evidence).unwrap(), value);
            value.as_object_mut().unwrap().remove(key);
            check_error(&value.to_string(), "evidence_fields");
        }
        for key in [
            "logical_turns",
            "upstream_requests",
            "input_tokens",
            "output_tokens",
            "cost_microusd",
        ] {
            let mut value = fixture();
            value["counts"][key] = Value::Null;
            let evidence = Evidence::from_json(&value.to_string()).unwrap();
            assert_eq!(serde_json::to_value(evidence).unwrap(), value);
            value["counts"].as_object_mut().unwrap().remove(key);
            check_error(&value.to_string(), "evidence_counts");
        }
    }

    #[test]
    fn evidence_rejects_duplicates_and_malformed_json_with_a_fixed_code() {
        let input = fixture().to_string();
        let escaped_duplicate =
            input.replace("\"counts\":{", "\"counts\":{\"input_\\u0074okens\":null,");
        for malformed in [
            "{synthetic".to_owned(),
            format!("{input}{{}}"),
            input.replacen('{', r#"{"source":"synthetic","#, 1),
            input.replace(
                "\"route_ref\":{",
                "\"route_ref\":{\"alias\":\"kaya/fixture\",",
            ),
            escaped_duplicate,
        ] {
            check_error(&malformed, "evidence_json");
        }
    }

    #[test]
    fn evidence_accepts_only_the_r2_source_outcome_reason_and_target_enums() {
        for (key, values, invalid, code) in [
            (
                "source",
                &["synthetic", "real_binary", "real_crate", "live_model"][..],
                "Synthetic",
                "evidence_source",
            ),
            (
                "outcome",
                &["PASS", "FAIL", "BLOCKED", "NOT_RUN"][..],
                "pass",
                "evidence_outcome",
            ),
            (
                "reason_code",
                &[
                    "ok",
                    "assertion_failed",
                    "authorization_missing",
                    "binary_unavailable",
                    "not_run",
                ][..],
                "synthetic_text",
                "evidence_reason",
            ),
        ] {
            for allowed in values {
                let mut value = fixture();
                value[key] = json!(allowed);
                let evidence = Evidence::from_json(&value.to_string()).unwrap();
                assert_eq!(serde_json::to_value(evidence).unwrap(), value);
            }
            let mut value = fixture();
            value[key] = json!(invalid);
            check_error(&value.to_string(), code);
        }
        for (platform, arch, allowed) in [
            ("darwin", "arm64", true),
            ("darwin", "x64", true),
            ("win32", "x64", true),
            ("win32", "arm64", false),
            ("linux", "x64", false),
            ("darwin", "aarch64", false),
        ] {
            let mut value = fixture();
            value["platform"] = json!(platform);
            value["arch"] = json!(arch);
            if allowed {
                assert!(Evidence::from_json(&value.to_string()).is_ok());
            } else {
                check_error(&value.to_string(), "evidence_target");
            }
        }
    }

    #[test]
    fn evidence_validates_identifiers_hashes_and_route_metadata() {
        for (key, bad, code) in [
            ("case_id", ".fixture".to_owned(), "evidence_identity"),
            ("run_id", "run-01\n".to_owned(), "evidence_identity"),
            ("run_id", "a".repeat(97), "evidence_identity"),
            ("os_build", "合成".to_owned(), "evidence_identity"),
            ("code_ref", "A".repeat(40), "evidence_identity"),
            ("artifact_sha256", "a".repeat(63), "evidence_hash"),
            ("schema_sha256", "A".repeat(64), "evidence_hash"),
        ] {
            let mut value = fixture();
            value[key] = json!(bad);
            check_error(&value.to_string(), code);
        }
        for (key, bad) in [
            ("provider_id", "fixture/id"),
            ("model_id", "C:/fixture/model"),
            ("model_id", "a:fixture"),
            ("model_id", "fixture//model"),
            ("model_id", "fixture/./model"),
            ("model_id", "fixture/../model"),
            ("model_id", "fixture/"),
            ("protocol", "custom"),
            ("alias", "kaya/Fixture"),
        ] {
            let mut value = fixture();
            value["route_ref"][key] = json!(bad);
            check_error(&value.to_string(), "evidence_route");
        }
        for protocol in ["responses", "chat_completions", "anthropic"] {
            let mut value = fixture();
            value["case_id"] = json!("a".repeat(96));
            value["route_ref"]["model_id"] = json!("a".repeat(200));
            value["route_ref"]["alias"] = json!(format!("kaya/{}", "a".repeat(96)));
            value["route_ref"]["protocol"] = json!(protocol);
            let evidence = Evidence::from_json(&value.to_string()).unwrap();
            assert_eq!(serde_json::to_value(evidence).unwrap(), value);
        }
    }

    #[test]
    fn evidence_normalizes_only_exact_safe_integer_counts() {
        let mut value = fixture();
        value["counts"]["input_tokens"] = json!("COUNT_TOKEN");
        let template = value.to_string();
        for (token, expected) in [
            ("null", Value::Null),
            ("0", json!(0)),
            ("-0", json!(0)),
            ("1.0", json!(1)),
            ("1e0", json!(1)),
            ("1.2500E+2", json!(125)),
            ("1200e-2", json!(12)),
            ("9007199254740991", json!(9_007_199_254_740_991_u64)),
            ("0.9007199254740991e16", json!(9_007_199_254_740_991_u64)),
            (&format!("0.{}1e401", "0".repeat(400)), json!(1)),
            (&format!("1{}e-400", "0".repeat(400)), json!(1)),
            (&format!("1.0e+{}1", "0".repeat(4096)), json!(10)),
            (&format!("-0.000e+{}", "9".repeat(4096)), json!(0)),
        ] {
            let input = template.replace("\"COUNT_TOKEN\"", token);
            let evidence =
                Evidence::from_json(&input).unwrap_or_else(|error| panic!("{}", error.code()));
            assert_eq!(
                serde_json::to_value(evidence).unwrap()["counts"]["input_tokens"],
                expected
            );
        }
        for token in [
            "-1",
            "-1e-400",
            "1e-400",
            "1.0000000000000001",
            "9007199254740992",
            "9007199254740991.0000000000001",
            "90071992547409920e-1",
            "1250e-3",
            "-1000e-3",
            "\"0\"",
            "false",
            "[]",
            "{}",
            &format!("1e+{}", "9".repeat(4096)),
            &format!("1e-{}", "9".repeat(4096)),
        ] {
            let input = template.replace("\"COUNT_TOKEN\"", token);
            check_error(&input, "evidence_counts");
            assert!(serde_json::from_str::<Evidence>(&input).is_err());
        }
        check_error(&template.replace("\"COUNT_TOKEN\"", "01"), "evidence_json");
    }
}
