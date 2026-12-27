//! Where the states come from on Linux: the PipeWire graph.
//!
//! crossc is a codec plugin inside PipeWire there and has no service to
//! ask, so what is shown is what the graph says of the buds: which SSC
//! profile is active, whether audio goes out and at which rate. What only
//! the plugin knows (bitrate, packets, MTU, delay) is left at its default,
//! and `view` shows no row for it.

use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossc_pipewire::graph::{self, Buds, Graph, Objects, Unreadable};
use crossc_status::{
    CodecMode, DeviceStatus, LinkPhase, LinkStatus, PROTOCOL_VERSION, PcmFormat, Snapshot,
};

use crate::view::{Feed, Outage};

/// After a change, wait this long for the rest of it: one profile switch
/// arrives as a burst of updates.
const SETTLE: Duration = Duration::from_millis(150);
/// How often to look for PipeWire while it is away.
const RETRY: Duration = Duration::from_secs(2);

fn device(b: &Buds) -> DeviceStatus {
    let base = DeviceStatus {
        id: b
            .address
            .clone()
            .unwrap_or_else(|| format!("device {}", b.device)),
        name: b.name.clone(),
        ..DeviceStatus::default()
    };
    let Some(sink) = &b.sink else {
        let profile = b.profile.as_deref().unwrap_or("off");
        return DeviceStatus {
            phase: LinkPhase::OtherCodec,
            phase_reason: format!(
                "The Bluetooth profile {profile} is active. Choose HiFi or UHQ in this \
                 icon's menu, or an SSC profile in the sound settings."
            ),
            ..base
        };
    };
    // The plugin takes 16-bit samples only for plain SSC (buds without HiFi).
    let sixteen = sink.format.as_deref().is_some_and(|f| f.starts_with("S16"));
    let mode = match (sink.uhq, sixteen) {
        (true, _) => CodecMode::Uhq,
        (false, false) => CodecMode::Hifi,
        (false, true) => CodecMode::Ssc,
    };
    let nominal = if sink.uhq { 96_000 } else { 48_000 };
    DeviceStatus {
        phase: if sink.running {
            LinkPhase::Streaming
        } else {
            LinkPhase::Ready
        },
        endpoint: sink
            .playing_rate
            .filter(|_| sink.running)
            .map(|rate| PcmFormat {
                sample_rate: rate as u32,
                ..PcmFormat::default()
            }),
        link: Some(LinkStatus {
            mode,
            stream_rate: sink.rate.map_or(nominal, |r| r as u32),
            stream_bits: if sixteen { 16 } else { 24 },
            ..LinkStatus::default()
        }),
        ..base
    }
}

/// The graph as a status: one device per pair of buds that offers SSC.
pub fn snapshot(g: &Graph, now_unix: u64) -> Snapshot {
    Snapshot {
        version: PROTOCOL_VERSION,
        time_unix: now_unix,
        devices: g.buds.iter().map(device).collect(),
        ..Snapshot::default()
    }
}

/// What a failure to read the graph means for the display.
pub fn outage(e: &Unreadable) -> Outage {
    match e {
        Unreadable::NoPwDump(_) => Outage::NoPwDump,
        Unreadable::NoPipeWire => Outage::NoPipeWire,
        Unreadable::Malformed(_) => Outage::GraphUnreadable,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The state right now, read once.
pub fn read_once() -> Feed {
    match graph::dump() {
        Ok(objects) => Feed::Live(Box::new(snapshot(&graph::graph(&objects), unix_now()))),
        Err(e) => Feed::Down(outage(&e)),
    }
}

/// A running [`connect`]. Dropping it ends the `pw-dump` it reads from.
pub struct Client {
    stopped: Arc<AtomicBool>,
    monitor: Arc<Mutex<Option<Child>>>,
}

impl Client {
    /// End it now: no more states, and no `pw-dump` left behind.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut m) = self.monitor.lock()
            && let Some(mut child) = m.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Follow the graph and hand every state that differs from the last to
/// `sink`, from a thread of its own, for as long as the returned client
/// lives. While PipeWire is away that is an outage, and it is looked for
/// again.
pub fn connect(mut sink: impl FnMut(Feed) + Send + 'static) -> Client {
    let stopped = Arc::new(AtomicBool::new(false));
    let monitor = Arc::new(Mutex::new(None));
    let client = Client {
        stopped: stopped.clone(),
        monitor: monitor.clone(),
    };
    std::thread::spawn(move || {
        let mut last = None;
        let mut send = |feed: Feed| {
            if last.as_ref() != Some(&feed) {
                last = Some(feed.clone());
                sink(feed);
            }
        };
        while !stopped.load(Ordering::SeqCst) {
            let down = match graph::monitor() {
                Ok((child, batches)) => {
                    if let Ok(mut m) = monitor.lock() {
                        *m = Some(child);
                    }
                    let mut objects = Objects::default();
                    let mut shown = None;
                    while let Ok(batch) = batches.recv() {
                        objects.apply(batch);
                        std::thread::sleep(SETTLE);
                        batches.try_iter().for_each(|b| objects.apply(b));
                        let g = objects.graph();
                        if shown.as_ref() != Some(&g) {
                            send(Feed::Live(Box::new(snapshot(&g, unix_now()))));
                            shown = Some(g);
                        }
                    }
                    if let Ok(mut m) = monitor.lock()
                        && let Some(mut child) = m.take()
                    {
                        let _ = child.wait();
                    }
                    Outage::NoPipeWire
                }
                Err(e) => outage(&e),
            };
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            send(Feed::Down(down));
            std::thread::sleep(RETRY);
        }
    });
    client
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{self, Glyph, Platform, Quality};
    use serde_json::{Value, json};

    const LINUX: Platform = Platform::Linux;

    /// `pw-dump` of a pair of buds on `profile`, with an SSC output node of
    /// `codec` in `state` taking `format` (if the profile is an SSC one) and
    /// one application stream at `playing` Hz linked to it.
    fn dump(profile: &str, codec: &str, state: &str, format: &str, playing: u64) -> Vec<Value> {
        let rate = if codec == "ssc_uhq" { 96000 } else { 48000 };
        vec![
            json!({"id": 0, "type": "PipeWire:Interface:Core",
                   "info": {"props": {"default.clock.allowed-rates": "[ 44100, 48000, 96000 ]"}}}),
            json!({"id": 70, "type": "PipeWire:Interface:Device",
                   "info": {"props": {"device.api": "bluez5", "device.description": "Galaxy Buds4 Pro",
                                      "device.name": "bluez_card.AA_BB_CC_DD_EE_FF",
                                      "api.bluez5.address": "AA:BB:CC:DD:EE:FF"},
                            "params": {"EnumProfile": [
                                {"index": 0, "name": "off"},
                                {"index": 2, "name": "a2dp-sink"},
                                {"index": 3, "name": "a2dp-sink-ssc"},
                                {"index": 4, "name": "a2dp-sink-ssc_uhq"}],
                                       "Profile": [{"name": profile}]}}}),
            json!({"id": 82, "type": "PipeWire:Interface:Node",
                   "info": {"state": state,
                            "props": {"media.class": "Audio/Sink", "device.id": 70, "api.bluez5.codec": codec},
                            "params": {"Format": [{"format": format, "rate": rate}]}}}),
            json!({"id": 90, "type": "PipeWire:Interface:Node",
                   "info": {"state": state,
                            "props": {"media.class": "Stream/Output/Audio"},
                            "params": {"Format": [{"format": "F32LE", "rate": playing}]}}}),
            json!({"id": 95, "type": "PipeWire:Interface:Link",
                   "info": {"output-node-id": 90, "input-node-id": 82}}),
        ]
    }

    fn feed(objects: &[Value]) -> Feed {
        Feed::Live(Box::new(snapshot(&graph::graph(objects), 1_800_000_000)))
    }

    fn one(objects: &[Value]) -> DeviceStatus {
        let mut s = snapshot(&graph::graph(objects), 0);
        assert_eq!(s.devices.len(), 1);
        s.devices.remove(0)
    }

    #[test]
    fn uhq_playing_is_a_uhq_stream() {
        let objects = dump("a2dp-sink-ssc_uhq", "ssc_uhq", "running", "S32LE", 96000);
        let d = one(&objects);
        assert_eq!(
            (d.id.as_str(), d.name.as_str()),
            ("AA:BB:CC:DD:EE:FF", "Galaxy Buds4 Pro")
        );
        assert_eq!(d.phase, LinkPhase::Streaming);
        let l = d.link.as_ref().unwrap();
        assert_eq!(
            (l.mode, l.stream_rate, l.stream_bits),
            (CodecMode::Uhq, 96_000, 24)
        );
        let f = feed(&objects);
        assert_eq!(view::glyph(&f), Glyph::Streaming(Quality::Uhq));
        assert_eq!(view::tooltip(LINUX, &f), "Buds4 Pro — UHQ 96 kHz/24");
    }

    #[test]
    fn an_idle_sink_is_ready_and_names_no_source() {
        let objects = dump("a2dp-sink-ssc", "ssc", "suspended", "S32LE", 44100);
        let d = one(&objects);
        assert_eq!(d.phase, LinkPhase::Ready);
        assert_eq!(d.endpoint, None);
        assert_eq!(d.link.as_ref().unwrap().mode, CodecMode::Hifi);
        let f = feed(&objects);
        assert_eq!(view::glyph(&f), Glyph::Ready(Quality::Hifi));
        assert_eq!(view::tooltip(LINUX, &f), "Buds4 Pro — HiFi 48 kHz/24, idle");
    }

    #[test]
    fn sixteen_bit_on_the_hifi_profile_is_plain_ssc() {
        let d = one(&dump("a2dp-sink-ssc", "ssc", "running", "S16LE", 48000));
        let l = d.link.unwrap();
        assert_eq!((l.mode, l.stream_bits), (CodecMode::Ssc, 16));
    }

    #[test]
    fn what_plays_at_another_rate_shows_as_resampled() {
        let objects = dump("a2dp-sink-ssc", "ssc", "running", "S32LE", 96000);
        let cards = view::cards(LINUX, &feed(&objects));
        let rows: Vec<_> = cards[0].sections.iter().flat_map(|s| &s.rows).collect();
        assert_eq!(
            rows.iter()
                .map(|r| (r.label, r.value.as_str()))
                .collect::<Vec<_>>(),
            [
                ("Source audio", "96 kHz"),
                ("Sent to the buds", "48 kHz · 24-bit")
            ]
        );
        assert_eq!(rows[1].detail.as_deref(), Some("resampled from 96 kHz"));
    }

    #[test]
    fn buds_on_another_codec_say_which_profile() {
        let objects = dump("a2dp-sink", "aac", "running", "S16LE", 48000);
        let d = one(&objects);
        assert_eq!(d.phase, LinkPhase::OtherCodec);
        assert!(d.link.is_none() && d.phase_reason.contains("profile a2dp-sink is active"));
        let f = feed(&objects);
        assert_eq!(view::glyph(&f), Glyph::Waiting);
        assert_eq!(view::tooltip(LINUX, &f), "Buds4 Pro — not on SSC");
        assert_eq!(view::cards(LINUX, &f)[0].badge, "Not on SSC");
    }

    #[test]
    fn no_buds_and_no_pipewire_have_their_own_words() {
        let none = feed(&dump("a2dp-sink", "aac", "idle", "S16LE", 48000)[..1]);
        assert_eq!(view::tooltip(LINUX, &none), "crossc — no buds");
        assert!(
            view::headline(LINUX, &none)
                .unwrap()
                .2
                .contains("SSC profiles")
        );
        for (e, o, icon) in [
            (Unreadable::NoPipeWire, Outage::NoPipeWire, Glyph::Off),
            (
                Unreadable::NoPwDump("x".into()),
                Outage::NoPwDump,
                Glyph::Problem,
            ),
            (
                Unreadable::Malformed("x".into()),
                Outage::GraphUnreadable,
                Glyph::Problem,
            ),
        ] {
            assert_eq!(outage(&e), o);
            assert_eq!(view::glyph(&Feed::Down(o)), icon);
        }
        assert_eq!(
            view::tooltip(LINUX, &Feed::Down(Outage::NoPipeWire)),
            "crossc — PipeWire not running"
        );
    }

    /// The graph has no bitrate, packet counters, MTU, delay or driver:
    /// the whole text for a stream is what it does know, and nothing else.
    #[test]
    fn the_report_of_a_stream_is_only_what_the_graph_knows() {
        let f = feed(&dump(
            "a2dp-sink-ssc_uhq",
            "ssc_uhq",
            "running",
            "S32LE",
            44100,
        ));
        assert_eq!(
            view::report(LINUX, &f),
            format!(
                "crossc status\n\
                 crossc tray {} · from the PipeWire graph\n\
                 \n\
                 Galaxy Buds4 Pro [AA:BB:CC:DD:EE:FF] — Streaming\n  \
                 UHQ (Ultra High Quality) · 24-bit\n  \
                 Source audio      44.1 kHz\n  \
                 Sent to the buds  96 kHz · 24-bit (resampled from 44.1 kHz)\n",
                env!("CARGO_PKG_VERSION")
            )
        );
    }
}
