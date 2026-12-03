//! crossc-pipewire: what crossc's Linux programs know about Galaxy Buds, and
//! how they switch them. On Linux crossc is a codec plugin inside PipeWire,
//! with no service to ask, so the PipeWire graph is the source.
//!
//! * [`graph`]: the buds, their SSC profiles and what plays into them, read
//!   with `pw-dump` (once, or followed with `pw-dump --monitor`).
//! * [`uhq`]: SSC HiFi or SSC UHQ, by hand or automatically while audio
//!   above 48 kHz plays (`crossc-cli uhq`, the tray's menu).
//!
//! Linux only: on other systems the crate is empty.

#![cfg(target_os = "linux")]

pub mod graph;
pub mod uhq;
