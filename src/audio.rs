//! Streaming `pw-dump --monitor --no-colors` decoder tracking active audio clients.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::Value;

const AUDIO_STREAMS: &[&str] = &["Stream/Output/Audio", "Stream/Input/Audio"];

/// Identity of a PipeWire client owning a running audio stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AudioClient {
    pub pid: Option<i32>,
    pub flatpak_instance: Option<String>,
    pub flatpak_app: Option<String>,
}

impl AudioClient {
    pub fn new(
        pid: Option<i32>,
        flatpak_instance: Option<String>,
        flatpak_app: Option<String>,
    ) -> Self {
        Self {
            pid,
            flatpak_instance,
            flatpak_app,
        }
    }

    pub fn from_pid(pid: Option<i32>) -> Self {
        Self {
            pid,
            flatpak_instance: None,
            flatpak_app: None,
        }
    }
}

#[derive(Deserialize)]
struct PwObject {
    id: Option<i64>,
    #[serde(rename = "type")]
    kind: Option<String>,
    info: Option<PwInfo>,
}

#[derive(Deserialize)]
struct PwInfo {
    state: Option<Value>,
    props: Option<PwProps>,
}

#[derive(Deserialize, Default)]
struct PwProps {
    #[serde(rename = "media.class")]
    media_class: Option<Value>,
    #[serde(rename = "client.id")]
    client_id: Option<Value>,
    #[serde(rename = "client.api")]
    client_api: Option<Value>,
    #[serde(rename = "pipewire.sec.pid")]
    sec_pid: Option<Value>,
    #[serde(rename = "application.process.id")]
    app_pid: Option<Value>,
    #[serde(rename = "pipewire.access.portal.app_id")]
    portal_app_id: Option<Value>,
    #[serde(rename = "pipewire.access.portal.instance_id")]
    portal_instance_id: Option<Value>,
}

fn value_to_i64(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_i32(val: Option<&Value>) -> Option<i32> {
    i32::try_from(value_to_i64(val)?).ok()
}

fn value_to_opt_string(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Follows `pw-dump --monitor` output and reports clients with a running audio stream.
#[derive(Debug, Default)]
pub struct AudioGraph {
    buf: Vec<u8>,
    streams: HashMap<i64, (Option<i64>, bool)>, // node id -> (client id, running)
    clients: HashMap<i64, AudioClient>,         // client id -> AudioClient
}

impl AudioGraph {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pending unparsed bytes buffered across chunk boundaries.
    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }

    /// Consume bytes from `pw-dump`; returns `Ok(true)` when at least one update array completed.
    pub fn feed(&mut self, data: &[u8]) -> Result<bool, serde_json::Error> {
        let mut done = false;
        let mut start = self.buf.len().saturating_sub(2);
        self.buf.extend_from_slice(data);

        // Top-level arrays are the only thing pw-dump closes in column 0.
        while let Some(rel_end) = find_subslice(&self.buf[start..], b"\n]\n") {
            let end = start + rel_end;
            let decoded = String::from_utf8_lossy(&self.buf[..end + 2]).into_owned();
            self.buf.drain(..end + 3);
            let text = decoded.trim();
            if !text.is_empty() {
                let stream = serde_json::Deserializer::from_str(text).into_iter::<Vec<PwObject>>();
                for item in stream {
                    for obj in item? {
                        self.apply_object(obj);
                    }
                }
            }
            start = 0;
            done = true;
        }
        Ok(done)
    }

    fn apply_object(&mut self, obj: PwObject) {
        let Some(oid) = obj.id else {
            return;
        };
        let Some(info) = obj.info else {
            self.streams.remove(&oid);
            self.clients.remove(&oid);
            return;
        };
        let props = info.props.unwrap_or_default();
        match obj.kind.as_deref() {
            Some("PipeWire:Interface:Node") => {
                let media_class = props
                    .media_class
                    .as_ref()
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if AUDIO_STREAMS.iter().any(|p| media_class.starts_with(p)) {
                    let client_id = value_to_i64(props.client_id.as_ref());
                    let running = info.state.as_ref().and_then(Value::as_str) == Some("running");
                    self.streams.insert(oid, (client_id, running));
                }
            }
            Some("PipeWire:Interface:Client") => {
                self.clients.insert(oid, Self::decode_client(&props));
            }
            _ => {}
        }
    }

    fn decode_client(props: &PwProps) -> AudioClient {
        let is_pulse = props.client_api.as_ref().and_then(Value::as_str) == Some("pipewire-pulse");
        if !is_pulse {
            return AudioClient::from_pid(value_to_i32(props.sec_pid.as_ref()));
        }
        // For PulseAudio clients sec.pid is pipewire-pulse itself, and the pid a
        // Flatpak reports is from its own pid namespace.
        if let Some(app) = props
            .portal_app_id
            .as_ref()
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return AudioClient::new(
                None,
                value_to_opt_string(props.portal_instance_id.as_ref()),
                Some(app.to_owned()),
            );
        }
        AudioClient::from_pid(value_to_i32(props.app_pid.as_ref()))
    }

    /// Return the set of clients that currently own at least one running audio stream.
    pub fn active(&self) -> HashSet<AudioClient> {
        let mut out = HashSet::new();
        for &(client_id, running) in self.streams.values() {
            if running
                && let Some(cid) = client_id
                && let Some(client) = self.clients.get(&cid)
            {
                out.insert(client.clone());
            }
        }
        out
    }
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn player(pid: Option<i32>) -> AudioClient {
        AudioClient::from_pid(pid)
    }

    fn pw_node(oid: i64, client: i64, state: &str, cls: &str) -> Value {
        json!({
            "id": oid,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": state,
                "props": {
                    "media.class": cls,
                    "client.id": client
                }
            }
        })
    }

    fn pw_bytes(objs: &[Value]) -> Vec<u8> {
        let mut s = serde_json::to_string_pretty(objs).unwrap();
        s.push('\n');
        s.into_bytes()
    }

    fn native_client() -> Value {
        json!({
            "id": 1,
            "type": "PipeWire:Interface:Client",
            "info": {
                "props": {
                    "pipewire.sec.pid": 11,
                    "application.process.id": 99
                }
            }
        })
    }

    fn pulse_client() -> Value {
        json!({
            "id": 2,
            "type": "PipeWire:Interface:Client",
            "info": {
                "props": {
                    "client.api": "pipewire-pulse",
                    "pipewire.sec.pid": 5,
                    "application.process.id": "22"
                }
            }
        })
    }

    #[test]
    fn pids() {
        let flatpak = json!({
            "id": 3,
            "type": "PipeWire:Interface:Client",
            "info": {
                "props": {
                    "client.api": "pipewire-pulse",
                    "application.process.id": 2,
                    "pipewire.access.portal.app_id": "org.x.Y",
                    "pipewire.access.portal.instance_id": "777"
                }
            }
        });
        let mut g = AudioGraph::new();
        let data = pw_bytes(&[
            native_client(),
            pulse_client(),
            flatpak,
            pw_node(10, 1, "running", "Stream/Output/Audio"),
            pw_node(11, 2, "running", "Stream/Input/Audio"),
            pw_node(12, 3, "running", "Stream/Output/Audio"),
        ]);
        assert!(g.feed(&data).unwrap());
        let expected: HashSet<_> = [
            player(Some(11)),
            player(Some(22)),
            AudioClient::new(None, Some("777".into()), Some("org.x.Y".into())),
        ]
        .into_iter()
        .collect();
        assert_eq!(g.active(), expected);
    }

    #[test]
    fn state_changes_and_removal() {
        let mut g = AudioGraph::new();
        g.feed(&pw_bytes(&[
            native_client(),
            pw_node(10, 1, "idle", "Stream/Output/Audio"),
        ]))
        .unwrap();
        assert!(g.active().is_empty());

        g.feed(&pw_bytes(&[pw_node(
            10,
            1,
            "running",
            "Stream/Output/Audio",
        )]))
        .unwrap();
        assert_eq!(g.active(), HashSet::from([player(Some(11))]));

        g.feed(&pw_bytes(&[json!({"id": 10, "info": null})]))
            .unwrap();
        assert!(g.active().is_empty());
    }

    #[test]
    fn sinks_and_video_do_not_count() {
        let mut g = AudioGraph::new();
        g.feed(&pw_bytes(&[
            native_client(),
            pw_node(10, 1, "running", "Audio/Sink"),
            pw_node(11, 1, "running", "Stream/Input/Video"),
            json!({"id": 12, "type": "PipeWire:Interface:Node", "info": {"props": null}}),
        ]))
        .unwrap();
        assert!(g.active().is_empty());
    }

    #[test]
    fn any_chunking() {
        let mut data = Vec::new();
        data.extend_from_slice(&pw_bytes(&[
            native_client(),
            pw_node(10, 1, "running", "Stream/Output/Audio"),
        ]));
        data.extend_from_slice(b"[\n]\n");
        data.extend_from_slice(&pw_bytes(&[pulse_client()]));
        data.extend_from_slice(&pw_bytes(&[pw_node(
            11,
            2,
            "running",
            "Stream/Output/Audio",
        )]));

        let expected = HashSet::from([player(Some(11)), player(Some(22))]);
        let mut seed: u64 = 1;
        let next_rand = |s: &mut u64, max: usize| -> usize {
            *s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((*s >> 33) as usize % max) + 1
        };

        for size in [1usize, 2, 3, 7, 64, data.len()] {
            for _ in 0..5 {
                let mut g = AudioGraph::new();
                let mut i = 0;
                let mut updates = 0usize;
                while i < data.len() {
                    let n = if size < 4 {
                        size
                    } else {
                        next_rand(&mut seed, size)
                    };
                    let end = (i + n).min(data.len());
                    if g.feed(&data[i..end]).unwrap() {
                        updates += 1;
                    }
                    i = end;
                }
                assert!(updates >= 1);
                assert_eq!(g.active(), expected);
                assert_eq!(g.buffered_len(), 0);
            }
        }
    }

    #[test]
    fn bare_empty_update() {
        let mut g = AudioGraph::new();
        let mut data = b"[]\n".to_vec();
        data.extend_from_slice(&pw_bytes(&[
            native_client(),
            pw_node(10, 1, "running", "Stream/Output/Audio"),
        ]));
        assert!(g.feed(&data).unwrap());
        assert_eq!(g.active(), HashSet::from([player(Some(11))]));
    }

    #[test]
    fn malformed_json_returns_err_and_invalid_utf8_is_replaced() {
        let mut g = AudioGraph::new();
        assert!(g.feed(b"[\n  not-json\n]\n").is_err());
        assert_eq!(g.buffered_len(), 0);

        let mut raw = b"[\n  {\"id\": 1, \"type\": \"PipeWire:Interface:Client\", \"info\": {\"props\": {\"node.name\": \"".to_vec();
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(b"\", \"pipewire.sec.pid\": 42}}},\n  {\"id\": 2, \"type\": \"PipeWire:Interface:Node\", \"info\": {\"state\": \"running\", \"props\": {\"media.class\": \"Stream/Output/Audio\", \"client.id\": 1}}}\n]\n");
        assert!(g.feed(&raw).unwrap());
        assert_eq!(g.active(), HashSet::from([player(Some(42))]));
    }
}
