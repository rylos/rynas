//! Topics and Home Assistant discovery messages (pure: no I/O, unit-tested).
//!
//! One device per camera (`rynas_<nas>_<camera id>`), four entities: `binary_sensor` motion,
//! `camera` snapshot, `select` record mode, `sensor` last event. Every config names the
//! availability topic `<base>/status` (the client's last will says `offline`).

use rynas_api_types::surveillance::{Camera, EventKind, RecordMode};
use serde_json::{Value, json};

/// The entities of a camera: (component, object id).
pub(super) const OBJECTS: [(&str, &str); 4] = [("binary_sensor", "motion"), ("camera", "snapshot"), ("select", "record_mode"), ("sensor", "last_event")];

/// The record modes as the `select` shows them.
pub(super) const MODES: [(&str, RecordMode); 3] = [("events", RecordMode::Events), ("continuous", RecordMode::Continuous), ("off", RecordMode::Off)];

/// Where things go: the base topic, the discovery prefix and this NAS's id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Topics {
    pub base: String,
    pub prefix: String,
    pub nas: String,
}

/// What an incoming message is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Incoming {
    /// `<base>/<id>/record_mode/set`.
    SetMode(u64),
    /// `<base>/<id>/trigger`.
    Trigger(u64),
    /// `<prefix>/<component>/rynas_<nas>_<id>/<object>/config`: one of this NAS's discovery
    /// configs (whether it is one of [`OBJECTS`]).
    Config { camera: u64, ours: bool },
    Other,
}

impl Topics {
    pub fn status(&self) -> String {
        format!("{}/status", self.base)
    }

    pub fn of(&self, camera: u64, what: &str) -> String {
        format!("{}/{camera}/{what}", self.base)
    }

    /// The device's and the config topics' node id.
    pub fn node(&self, camera: u64) -> String {
        format!("rynas_{}_{camera}", self.nas)
    }

    pub fn config(&self, component: &str, camera: u64, object: &str) -> String {
        format!("{}/{component}/{}/{object}/config", self.prefix, self.node(camera))
    }

    /// The subscriptions for commands.
    pub fn commands(&self) -> [String; 2] {
        [format!("{}/+/record_mode/set", self.base), format!("{}/+/trigger", self.base)]
    }

    /// The subscription that finds configs left from cameras deleted while the client was away.
    pub fn sweep(&self) -> String {
        format!("{}/+/+/+/config", self.prefix)
    }

    /// Reads an incoming topic.
    pub fn parse(&self, topic: &str) -> Incoming {
        if let Some(rest) = topic.strip_prefix(&self.base).and_then(|r| r.strip_prefix('/')) {
            let parts: Vec<&str> = rest.split('/').collect();
            match parts.as_slice() {
                [id, "record_mode", "set"] => {
                    if let Some(id) = camera_id(id) {
                        return Incoming::SetMode(id);
                    }
                }
                [id, "trigger"] => {
                    if let Some(id) = camera_id(id) {
                        return Incoming::Trigger(id);
                    }
                }
                _ => {}
            }
        }
        if let Some(rest) = topic.strip_prefix(&self.prefix).and_then(|r| r.strip_prefix('/')) {
            let parts: Vec<&str> = rest.split('/').collect();
            if let [component, node, object, "config"] = parts.as_slice() {
                let mine = format!("rynas_{}_", self.nas);
                if let Some(id) = node.strip_prefix(&mine).and_then(camera_id) {
                    let ours = OBJECTS.iter().any(|(c, o)| c == component && o == object);
                    return Incoming::Config { camera: id, ours };
                }
            }
        }
        Incoming::Other
    }

    /// The four discovery configs of `cam`: (topic, JSON).
    pub fn configs(&self, cam: &Camera, version: &str) -> Vec<(String, String)> {
        let id = cam.id;
        let mut device = json!({ "identifiers": [self.node(id)], "name": cam.name });
        for (k, v) in [("manufacturer", &cam.vendor), ("model", &cam.model), ("sw_version", &cam.firmware)] {
            if !v.is_empty() {
                device[k] = Value::String(v.clone());
            }
        }
        let common = |object: &str, name: &str| {
            json!({
                "name": name,
                "unique_id": format!("{}_{object}", self.node(id)),
                "availability_topic": self.status(),
                "payload_available": "online",
                "payload_not_available": "offline",
                "device": device,
                "origin": { "name": "rynas", "sw_version": version },
            })
        };
        let mut motion = common("motion", "Motion");
        motion["device_class"] = json!("motion");
        motion["state_topic"] = json!(self.of(id, "motion"));
        motion["payload_on"] = json!("ON");
        motion["payload_off"] = json!("OFF");
        let mut snapshot = common("snapshot", "Snapshot");
        snapshot["topic"] = json!(self.of(id, "snapshot"));
        let mut mode = common("record_mode", "Record mode");
        mode["entity_category"] = json!("config");
        mode["state_topic"] = json!(self.of(id, "record_mode"));
        mode["command_topic"] = json!(self.of(id, "record_mode/set"));
        mode["options"] = json!(MODES.iter().map(|(n, _)| *n).collect::<Vec<_>>());
        let mut last = common("last_event", "Last event");
        last["device_class"] = json!("timestamp");
        last["state_topic"] = json!(self.of(id, "last_event"));
        last["value_template"] = json!("{{ value_json.time }}");
        last["json_attributes_topic"] = json!(self.of(id, "last_event"));
        [motion, snapshot, mode, last]
            .into_iter()
            .zip(OBJECTS)
            .map(|(v, (component, object))| (self.config(component, id, object), v.to_string()))
            .collect()
    }
}

/// A camera id in a topic: digits only, no leading zero.
fn camera_id(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 19 || !s.bytes().all(|b| b.is_ascii_digit()) || s.starts_with('0') {
        return None;
    }
    s.parse().ok()
}

/// A record mode command's payload (`events`, `continuous`, `off`; spaces around and case
/// aside); anything else is refused.
pub(super) fn parse_mode(payload: &[u8]) -> Option<RecordMode> {
    if payload.len() > 32 {
        return None;
    }
    let s = std::str::from_utf8(payload).ok()?.trim();
    MODES.iter().find(|(n, _)| n.eq_ignore_ascii_case(s)).map(|(_, m)| *m)
}

pub(super) fn mode_name(m: RecordMode) -> &'static str {
    MODES.iter().find(|(_, x)| *x == m).map_or("events", |(n, _)| n)
}

/// A trigger's payload: `ON` or empty starts (or extends) an event, `OFF` ends it; anything
/// else is refused.
pub(super) fn parse_trigger(payload: &[u8]) -> Option<bool> {
    let s = std::str::from_utf8(payload).ok()?.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("on") {
        Some(true)
    } else if s.eq_ignore_ascii_case("off") {
        Some(false)
    } else {
        None
    }
}

/// ISO 8601 (UTC) of a Unix time in ms.
pub(super) fn iso(ms: u64) -> String {
    jiff::Timestamp::from_millisecond(ms as i64).map(|t| t.to_string()).unwrap_or_default()
}

fn kind_name(kind: EventKind) -> Value {
    serde_json::to_value(kind).unwrap_or(Value::Null)
}

/// `<base>/<cam>/event`: a motion start or end.
pub(super) fn event_json(camera: u64, kind: EventKind, active: bool, at_ms: u64) -> String {
    json!({ "camera_id": camera, "kind": kind_name(kind), "active": active, "at_ms": at_ms, "time": iso(at_ms) }).to_string()
}

/// `<base>/<cam>/last_event` (the sensor's state and attributes).
pub(super) fn last_event_json(kind: EventKind, at_ms: u64) -> String {
    json!({ "time": iso(at_ms), "kind": kind_name(kind), "at_ms": at_ms }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t() -> Topics {
        Topics { base: "rynas/surveillance".into(), prefix: "homeassistant".into(), nas: "abc123".into() }
    }

    #[test]
    fn topics_are_read() {
        let t = t();
        assert_eq!(t.parse("rynas/surveillance/4/record_mode/set"), Incoming::SetMode(4));
        assert_eq!(t.parse("rynas/surveillance/4/trigger"), Incoming::Trigger(4));
        assert_eq!(t.parse("rynas/surveillance/04/trigger"), Incoming::Other);
        assert_eq!(t.parse("rynas/surveillance/x/trigger"), Incoming::Other);
        assert_eq!(t.parse("rynas/surveillance/4/trigger/x"), Incoming::Other);
        assert_eq!(t.parse("rynas/surveillancex/4/trigger"), Incoming::Other);
        assert_eq!(t.parse("homeassistant/select/rynas_abc123_7/record_mode/config"), Incoming::Config { camera: 7, ours: true });
        assert_eq!(t.parse("homeassistant/switch/rynas_abc123_7/old/config"), Incoming::Config { camera: 7, ours: false });
        assert_eq!(t.parse("homeassistant/select/rynas_other_7/record_mode/config"), Incoming::Other);
    }

    #[test]
    fn payloads_are_checked() {
        assert_eq!(parse_mode(b" Continuous\n"), Some(RecordMode::Continuous));
        assert_eq!(parse_mode(b"off"), Some(RecordMode::Off));
        assert_eq!(parse_mode(b"always"), None);
        assert_eq!(parse_mode(&[0xff, 0xfe]), None);
        assert_eq!(parse_mode(&[b'o'; 64]), None);
        assert_eq!(parse_trigger(b""), Some(true));
        assert_eq!(parse_trigger(b"ON"), Some(true));
        assert_eq!(parse_trigger(b"off"), Some(false));
        assert_eq!(parse_trigger(b"1"), None);
    }

    #[test]
    fn one_device_per_camera_with_stable_ids() {
        let cam = Camera { id: 3, name: "Camera three".into(), vendor: "Vendor".into(), ..Default::default() };
        let c = t().configs(&cam, "1.2.3");
        assert_eq!(c.len(), 4);
        assert_eq!(c[0].0, "homeassistant/binary_sensor/rynas_abc123_3/motion/config");
        for (_, body) in &c {
            let v: Value = serde_json::from_str(body).unwrap();
            assert_eq!(v["device"]["identifiers"][0], "rynas_abc123_3");
            assert_eq!(v["device"]["manufacturer"], "Vendor");
            assert!(v["device"].get("model").is_none());
            assert_eq!(v["availability_topic"], "rynas/surveillance/status");
            assert!(v["unique_id"].as_str().unwrap().starts_with("rynas_abc123_3_"));
        }
        let mode: Value = serde_json::from_str(&c[2].1).unwrap();
        assert_eq!(mode["options"], json!(["events", "continuous", "off"]));
        assert_eq!(mode["command_topic"], "rynas/surveillance/3/record_mode/set");
        assert_eq!(iso(0), "1970-01-01T00:00:00Z");
    }
}
