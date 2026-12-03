//! Galaxy Buds in the PipeWire graph, read with `pw-dump`.
//!
//! The PipeWire plugin registers two codecs on the buds' SSC endpoint, `ssc`
//! (HiFi 48 kHz/24) and `ssc_uhq` (UHQ 96 kHz/24), which PipeWire shows as the
//! profiles `a2dp-sink-ssc` and `a2dp-sink-ssc_uhq`.

use std::collections::HashMap;
use std::io::BufReader;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

use serde_json::Value;

pub const PROFILE_HIFI: &str = "a2dp-sink-ssc";
pub const PROFILE_UHQ: &str = "a2dp-sink-ssc_uhq";

/// Audio above this rate asks for UHQ.
pub const HIFI_RATE: u64 = 48_000;

/// A pair of buds whose device offers the SSC profiles.
#[derive(Debug, PartialEq, Eq)]
pub struct Buds {
    pub device: u64,
    pub name: String,
    pub address: Option<String>,
    pub profile: Option<String>,
    pub hifi_index: Option<u64>,
    pub uhq_index: Option<u64>,
    /// The SSC output node, while one of the SSC profiles is active.
    pub sink: Option<Sink>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Sink {
    pub node: u64,
    pub uhq: bool,
    pub rate: Option<u64>,
    /// A running stream above 48 kHz plays into this sink.
    pub hires_playing: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Graph {
    pub buds: Vec<Buds>,
    pub allowed_rates: Option<String>,
}

fn props(o: &Value) -> &Value {
    &o["info"]["props"]
}

fn id_of(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.parse().ok())
}

fn first_param<'a>(o: &'a Value, name: &str) -> Option<&'a Value> {
    o["info"]["params"][name].as_array()?.first()
}

fn is(o: &Value, kind: &str) -> bool {
    o["type"].as_str().is_some_and(|t| t.ends_with(kind))
}

/// What matters here, out of a `pw-dump` object list.
pub fn graph(objects: &[Value]) -> Graph {
    let nodes: Vec<&Value> = objects.iter().filter(|o| is(o, ":Node")).collect();
    let links: Vec<(u64, u64)> = objects
        .iter()
        .filter(|o| is(o, ":Link"))
        .filter_map(|o| {
            Some((
                id_of(&o["info"]["output-node-id"])?,
                id_of(&o["info"]["input-node-id"])?,
            ))
        })
        .collect();
    let hires_running = |node: u64| {
        nodes.iter().any(|n| {
            id_of(&n["id"]) == Some(node)
                && props(n)["media.class"]
                    .as_str()
                    .is_some_and(|c| c.starts_with("Stream/Output/Audio"))
                && n["info"]["state"] == "running"
                && first_param(n, "Format")
                    .and_then(|f| f["rate"].as_u64())
                    .is_some_and(|r| r > HIFI_RATE)
        })
    };

    let buds = objects
        .iter()
        .filter(|o| is(o, ":Device") && props(o)["device.api"] == "bluez5")
        .filter_map(|d| {
            let device = id_of(&d["id"])?;
            let profiles = d["info"]["params"]["EnumProfile"].as_array();
            let index = |name: &str| {
                profiles?
                    .iter()
                    .find(|p| p["name"] == name)
                    .and_then(|p| p["index"].as_u64())
            };
            let (hifi_index, uhq_index) = (index(PROFILE_HIFI), index(PROFILE_UHQ));
            if hifi_index.is_none() && uhq_index.is_none() {
                return None;
            }
            let sink = nodes
                .iter()
                .find(|n| {
                    props(n)["media.class"] == "Audio/Sink"
                        && id_of(&props(n)["device.id"]) == Some(device)
                        && matches!(
                            props(n)["api.bluez5.codec"].as_str(),
                            Some("ssc" | "ssc_uhq")
                        )
                })
                .and_then(|n| {
                    let node = id_of(&n["id"])?;
                    Some(Sink {
                        node,
                        uhq: props(n)["api.bluez5.codec"] == "ssc_uhq",
                        rate: first_param(n, "Format").and_then(|f| f["rate"].as_u64()),
                        hires_playing: links
                            .iter()
                            .any(|&(out, inp)| inp == node && hires_running(out)),
                    })
                });
            Some(Buds {
                device,
                address: props(d)["api.bluez5.address"].as_str().map(str::to_string),
                name: props(d)["device.description"]
                    .as_str()
                    .or(props(d)["device.name"].as_str())
                    .unwrap_or("Bluetooth device")
                    .to_string(),
                profile: first_param(d, "Profile")
                    .and_then(|p| p["name"].as_str())
                    .map(str::to_string),
                hifi_index,
                uhq_index,
                sink,
            })
        })
        .collect();

    let allowed_rates = objects
        .iter()
        .find(|o| is(o, ":Core"))
        .and_then(|c| props(c)["default.clock.allowed-rates"].as_str())
        .map(str::to_string);
    Graph {
        buds,
        allowed_rates,
    }
}

/// The graph's objects as they are now.
pub fn dump() -> Result<Vec<Value>, String> {
    let o = Command::new("pw-dump")
        .arg("--no-colors")
        .output()
        .map_err(|e| format!("cannot run pw-dump ({e}); is PipeWire installed?"))?;
    if !o.status.success() {
        return Err("pw-dump failed; is PipeWire running?".into());
    }
    serde_json::from_slice(&o.stdout).map_err(|e| format!("pw-dump output: {e}"))
}

/// Recursive merge of a `pw-dump --monitor` update into the object it updates.
fn merge(into: &mut Value, update: Value) {
    match (into, update) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(&k) {
                    Some(old) if old.is_object() && v.is_object() => merge(old, v),
                    _ => {
                        a.insert(k, v);
                    }
                }
            }
        }
        (slot, v) => *slot = v,
    }
}

/// The graph's objects, kept up to date from `pw-dump --monitor` batches.
#[derive(Debug, Default)]
pub struct Objects(HashMap<u64, Value>);

impl Objects {
    /// Take in one batch: new objects, updates to known ones, removals.
    pub fn apply(&mut self, batch: Vec<Value>) {
        for o in batch {
            let Some(id) = id_of(&o["id"]) else { continue };
            if o["info"].is_null() && o.get("metadata").is_none() {
                self.0.remove(&id);
            } else if let Some(old) = self.0.get_mut(&id) {
                merge(old, o);
            } else {
                self.0.insert(id, o);
            }
        }
    }

    pub fn graph(&self) -> Graph {
        let list: Vec<Value> = self.0.values().cloned().collect();
        graph(&list)
    }
}

/// One `pw-dump --monitor` session: its batches arrive on the returned channel
/// until PipeWire goes away.
pub fn monitor() -> Result<(Child, mpsc::Receiver<Vec<Value>>), String> {
    let mut child = Command::new("pw-dump")
        .args(["--monitor", "--no-colors"])
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run pw-dump: {e}"))?;
    let stdout = child.stdout.take().ok_or("pw-dump has no output")?;
    let (tx, rx) = mpsc::channel::<Vec<Value>>();
    std::thread::spawn(move || {
        let stream =
            serde_json::Deserializer::from_reader(BufReader::new(stdout)).into_iter::<Vec<Value>>();
        for batch in stream {
            let Ok(b) = batch else { break };
            if tx.send(b).is_err() {
                break;
            }
        }
    });
    Ok((child, rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn objects(stream_rate: u64, stream_state: &str, codec: &str) -> Vec<Value> {
        vec![
            json!({"id": 0, "type": "PipeWire:Interface:Core",
                   "info": {"props": {"default.clock.allowed-rates": "[ 44100, 48000, 88200, 96000 ]"}}}),
            json!({"id": 70, "type": "PipeWire:Interface:Device",
                   "info": {"props": {"device.api": "bluez5", "device.description": "Buds4 Pro",
                                      "device.name": "bluez_card.5C_D3_3D_36_59_51"},
                            "params": {"EnumProfile": [
                                {"index": 0, "name": "off"},
                                {"index": 2, "name": "a2dp-sink"},
                                {"index": 3, "name": "a2dp-sink-ssc"},
                                {"index": 4, "name": "a2dp-sink-ssc_uhq"}],
                                       "Profile": [{"index": 3, "name": "a2dp-sink-ssc"}]}}}),
            json!({"id": 82, "type": "PipeWire:Interface:Node",
                   "info": {"state": "running",
                            "props": {"media.class": "Audio/Sink", "device.id": 70, "api.bluez5.codec": codec},
                            "params": {"Format": [{"rate": 48000}]}}}),
            json!({"id": 90, "type": "PipeWire:Interface:Node",
                   "info": {"state": stream_state,
                            "props": {"media.class": "Stream/Output/Audio"},
                            "params": {"Format": [{"rate": stream_rate}]}}}),
            json!({"id": 95, "type": "PipeWire:Interface:Link",
                   "info": {"output-node-id": 90, "input-node-id": 82}}),
        ]
    }

    #[test]
    fn reads_buds_profiles_and_hires_streams() {
        let g = graph(&objects(96000, "running", "ssc"));
        assert_eq!(g.buds.len(), 1);
        let b = &g.buds[0];
        assert_eq!(
            (b.device, b.hifi_index, b.uhq_index),
            (70, Some(3), Some(4))
        );
        assert_eq!(b.profile.as_deref(), Some("a2dp-sink-ssc"));
        let s = b.sink.as_ref().unwrap();
        assert!(!s.uhq && s.hires_playing && s.rate == Some(48000));
        assert!(g.allowed_rates.unwrap().contains("96000"));
    }

    #[test]
    fn only_running_streams_above_48k_count() {
        let s = |rate, state| {
            graph(&objects(rate, state, "ssc")).buds[0]
                .sink
                .as_ref()
                .unwrap()
                .hires_playing
        };
        assert!(!s(48000, "running"));
        assert!(!s(44100, "running"));
        assert!(!s(96000, "idle"));
        assert!(s(88200, "running"));
    }

    #[test]
    fn buds_on_another_codec_have_no_ssc_sink() {
        let g = graph(&objects(96000, "running", "aac"));
        assert!(g.buds[0].sink.is_none());
    }

    #[test]
    fn monitor_updates_merge() {
        let mut o = json!({"id": 1, "info": {"state": "idle", "props": {"a": 1}}});
        merge(&mut o, json!({"id": 1, "info": {"state": "running"}}));
        assert_eq!(o["info"]["state"], "running");
        assert_eq!(o["info"]["props"]["a"], 1);
    }
}
