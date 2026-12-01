//! What the app knows about the headphones, kept up to date from replies and
//! notifications. Built on [`Session`], still without I/O.
//!
//! After [`Client::start`] it runs the read-only start-up sequence (protocol
//! info, model, firmware, supported functions, battery, NC/ASM, EQ) one
//! request at a time, then refreshes the battery every
//! [`BATTERY_REFRESH_MS`]. Notifications update the state at any time.
//!
//! [`Client::command`] queues a setting change. The state is not changed by
//! sending it: only the headphones' confirmation (a notification) changes it,
//! so the app never shows a setting the headphones did not report.

use std::collections::VecDeque;

#[cfg(doc)]
use crate::message::CODEC_SBC;
use crate::message::{Charging, DeviceInfoKind, Message, NcAsmMode, Request};
use crate::session::{Config, Event, Outcome, Session};

/// Battery refresh period. A choice of ours, not a protocol requirement.
pub const BATTERY_REFRESH_MS: u64 = 60_000;

/// How many times a request that was acknowledged but never answered is sent
/// again before it is reported as failed. On our XM3 (2026-11-07) the model
/// name request once got an ACK and no reply; a second try is cheap.
pub const NO_REPLY_RETRIES: u8 = 1;

/// The read-only requests sent after connecting, in this order. It is the order
/// of our XM3 guided capture, so the replay test exercises it end to end.
pub const STARTUP: [Request; 7] = [
    Request::ProtocolInfo,
    Request::DeviceInfo(DeviceInfoKind::ModelName),
    Request::DeviceInfo(DeviceInfoKind::Firmware),
    Request::SupportedFunctions,
    Request::Battery,
    Request::NoiseCancelling,
    Request::Equalizer,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    pub level: u8,
    pub charging: Charging,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Equalizer {
    pub preset: u8,
    pub clear_bass: i8,
    pub bands: [i8; 5],
}

/// Everything learned so far. `None` means "not received", never a default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceState {
    pub protocol_version: Option<u16>,
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub functions: Option<Vec<u8>>,
    pub battery: Option<Battery>,
    pub nc_asm: Option<NcAsmMode>,
    /// From the last NC/ASM message: true when the headphones use the
    /// three-way NC / wind / ambient setting (byte 3 = `0x02`).
    pub nc_three_way: Option<bool>,
    /// From the last NC/ASM message: the ambient level byte, also reported
    /// while ambient sound is not the active mode.
    pub ambient_level: Option<u8>,
    pub equalizer: Option<Equalizer>,
    /// Audio codec code from the last codec message (see [`CODEC_SBC`]).
    /// Not asked at start-up: the headphones notify it when it changes.
    pub codec: Option<u8>,
}

/// Output of the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// Write these bytes to the socket.
    Send(Vec<u8>),
    /// [`Client::state`] changed.
    StateChanged,
    /// A request ended without a reply. `outcome` says why.
    RequestFailed { opcode: u8, outcome: Outcome },
    /// The headphones sent something that could not be decoded.
    ProtocolError(String),
    /// The headphones ask about the last change (see [`Message::Alert`]).
    /// When `asks` is true they wait for [`Request::AnswerAlert`].
    Alert { message: u8, asks: bool },
}

#[derive(Debug)]
pub struct Client {
    session: Session,
    queue: VecDeque<Request>,
    state: DeviceState,
    started: bool,
    last_battery_request: Option<u64>,
    /// The request on the wire and how many retries it has left.
    in_flight: Option<(Request, u8)>,
    /// A request put back at the front of the queue and the retries it has
    /// left. Kept with the request: an alert answer that jumps ahead of it
    /// must not take its count (audit 2026-11-21, M2).
    retries_override: Option<(Request, u8)>,
}

impl Client {
    pub fn new(config: Config) -> Self {
        Self {
            session: Session::new(config),
            queue: VecDeque::new(),
            state: DeviceState::default(),
            started: false,
            last_battery_request: None,
            in_flight: None,
            retries_override: None,
        }
    }

    pub fn state(&self) -> &DeviceState {
        &self.state
    }

    /// True once [`Client::start`] ran and nothing is queued or waiting for
    /// an answer: the start-up sequence and any command are finished,
    /// answered or failed. The periodic battery refresh queues a request
    /// again after [`BATTERY_REFRESH_MS`].
    pub fn is_idle(&self) -> bool {
        self.started && self.queue.is_empty() && self.in_flight.is_none() && !self.session.is_busy()
    }

    /// Queues the start-up sequence and sends its first request.
    pub fn start(&mut self, now: u64) -> Vec<ClientEvent> {
        self.started = true;
        self.queue.extend(STARTUP);
        let mut out = Vec::new();
        self.send_next(now, &mut out);
        out
    }

    /// Processes bytes read from the socket.
    pub fn receive(&mut self, bytes: &[u8], now: u64) -> Vec<ClientEvent> {
        let events = self.session.receive(bytes, now);
        self.handle(events, now)
    }

    /// Call regularly (for example every 50 ms): timeouts, resends and the
    /// periodic battery refresh.
    pub fn poll(&mut self, now: u64) -> Vec<ClientEvent> {
        if self.started
            && self.queue.is_empty()
            && !self.session.is_busy()
            && self
                .last_battery_request
                .is_some_and(|t| now.saturating_sub(t) >= BATTERY_REFRESH_MS)
        {
            self.queue.push_back(Request::Battery);
        }
        let events = self.session.poll(now);
        self.handle(events, now)
    }

    /// Queues a request, typically a setting change, and sends it as soon as
    /// the channel is free. The last queued, not yet sent change of the same
    /// kind is replaced, so dragging a slider sends only the latest value,
    /// but only when no other setting waits after it: a preset and the
    /// bands meant for it stay in order (audit of Knurl 2026-11-28, A4:
    /// "Copy to Custom 1" then a Sony preset wrote the bands to the wrong
    /// slot).
    pub fn command(&mut self, request: Request, now: u64) -> Vec<ClientEvent> {
        if request.is_setting() {
            let kind = std::mem::discriminant(&request);
            if let Some(i) = self
                .queue
                .iter()
                .rposition(|r| std::mem::discriminant(r) == kind)
                && !self.queue.iter().skip(i + 1).any(|r| r.is_setting())
            {
                self.queue.remove(i);
            }
        }
        // The headphones are waiting for an answer: it goes before the rest.
        if matches!(request, Request::AnswerAlert { .. }) {
            self.queue.push_front(request);
            // The question came instead of the equalizer read-back (the alert
            // answered it), so read the equalizer again after the answer.
            if !self.queue.contains(&Request::Equalizer) {
                self.queue.insert(1, Request::Equalizer);
            }
        } else if request.is_eq_change() {
            // The headphones do not always confirm an equalizer change, so it
            // is read back; one read after the last change is enough.
            self.queue.retain(|r| *r != Request::Equalizer);
            self.queue.push_back(request);
            self.queue.push_back(Request::Equalizer);
        } else {
            self.queue.push_back(request);
        }
        let mut out = Vec::new();
        self.send_next(now, &mut out);
        out
    }

    fn handle(&mut self, events: Vec<Event>, now: u64) -> Vec<ClientEvent> {
        let mut out = Vec::new();
        for event in events {
            match event {
                Event::Send(wire) => out.push(ClientEvent::Send(wire)),
                Event::Received {
                    message, payload, ..
                } => match message {
                    Ok(message @ Message::NcAsm { .. }) => {
                        // decode() checked the length; the raw bytes carry what
                        // NcAsmMode does not: the setting group and the level.
                        let s = &mut self.state;
                        let before = (s.nc_three_way, s.ambient_level);
                        s.nc_three_way = payload.get(3).map(|&b| b == 0x02);
                        s.ambient_level = payload.get(7).copied();

                        let detail_changed = before != (s.nc_three_way, s.ambient_level);
                        if self.apply(message) || detail_changed {
                            out.push(ClientEvent::StateChanged);
                        }
                    }
                    Ok(Message::Alert { message, asks }) => {
                        out.push(ClientEvent::Alert { message, asks });
                    }
                    // Reported even when unchanged: after an equalizer change
                    // the window must drop the values it is still showing.
                    Ok(message @ Message::Equalizer { .. }) => {
                        self.apply(message);
                        out.push(ClientEvent::StateChanged);
                    }
                    Ok(message) => {
                        if self.apply(message) {
                            out.push(ClientEvent::StateChanged);
                        }
                    }
                    // The bytes go with the error, so a report from a user is
                    // enough to fix the decoder.
                    Err(e) => out.push(ClientEvent::ProtocolError(format!(
                        "{e} (payload {})",
                        hex(&payload)
                    ))),
                },
                Event::Duplicate => {}
                Event::RequestDone { opcode, outcome } => {
                    let in_flight = self.in_flight.take();
                    match (outcome, in_flight) {
                        (Outcome::Answered, _) => {}
                        (Outcome::NoReply, Some((request, left))) if left > 0 => {
                            self.queue.push_front(request);
                            self.retries_override = Some((request, left - 1));
                        }
                        _ => out.push(ClientEvent::RequestFailed { opcode, outcome }),
                    }
                }
                Event::Invalid(text) => out.push(ClientEvent::ProtocolError(text)),
            }
        }
        self.send_next(now, &mut out);
        out
    }

    fn send_next(&mut self, now: u64, out: &mut Vec<ClientEvent>) {
        if self.session.is_busy() {
            return;
        }
        let Some(request) = self.queue.pop_front() else {
            return;
        };
        if request == Request::Battery {
            self.last_battery_request = Some(now);
        }
        let sent = if request.expects_reply() {
            self.session.send(request.payload(), now)
        } else {
            self.session.send_without_reply(request.payload(), now)
        };
        match sent {
            Ok(wire) => {
                let left = match self.retries_override.take() {
                    Some((retried, left)) if retried == request => left,
                    other => {
                        // Another request went first: the retry keeps its count.
                        self.retries_override = other;
                        NO_REPLY_RETRIES
                    }
                };
                self.in_flight = Some((request, left));
                out.push(ClientEvent::Send(wire));
            }
            // Not reachable while is_busy is checked above; if it ever is,
            // the request waits instead of being lost.
            Err(_) => self.queue.push_front(request),
        }
    }

    /// Updates the state; returns whether anything changed.
    fn apply(&mut self, message: Message) -> bool {
        let s = &mut self.state;
        let before = s.clone();
        match message {
            Message::ProtocolInfo { version } => s.protocol_version = Some(version),
            Message::ModelName(m) => s.model = Some(m),
            Message::Firmware(f) => s.firmware = Some(f),
            Message::SupportedFunctions(f) => s.functions = Some(f),
            Message::Battery {
                level, charging, ..
            } => s.battery = Some(Battery { level, charging }),
            Message::NcAsm { mode, .. } => s.nc_asm = Some(mode),
            Message::Equalizer {
                preset,
                clear_bass,
                bands,
                ..
            } => {
                s.equalizer = Some(Equalizer {
                    preset,
                    clear_bass,
                    bands,
                })
            }
            Message::Codec { codec, .. } => s.codec = Some(codec),
            Message::Alert { .. } | Message::Volume(_) | Message::Unknown(_) => {}
        }
        *s != before
    }
}

/// "A9 01 20" style hex for messages.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// True for a device name this app supports. Names as the headphones report
/// them to Windows; only these two models are tested.
pub fn is_supported_model(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    !upper.starts_with("LE_") && (upper.contains("WH-1000XM3") || upper.contains("WH-1000XM4"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_models() {
        assert!(is_supported_model("WH-1000XM3"));
        assert!(is_supported_model("WH-1000XM4"));
        assert!(!is_supported_model("LE_WH-1000XM3"));
        assert!(!is_supported_model("WH-1000XM5"));
    }

    #[test]
    fn start_sends_protocol_info_first() {
        let mut c = Client::new(Config::default());
        let out = c.start(0);
        assert_eq!(
            out,
            vec![ClientEvent::Send(vec![
                0x3E, 0x0C, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x0E, 0x3C
            ])]
        );
        assert_eq!(c.state(), &DeviceState::default());
    }

    fn sent_payloads(out: &[ClientEvent]) -> Vec<Vec<u8>> {
        out.iter()
            .filter_map(|e| match e {
                ClientEvent::Send(w) if w[1] == 0x0C => Some(w[7..w.len() - 2].to_vec()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn acked_but_unanswered_request_is_sent_once_more_then_reported() {
        let cfg = Config {
            ack_timeout_ms: 10,
            max_attempts: 1,
            reply_timeout_ms: 100,
        };
        let mut c = Client::new(cfg);
        let first = c.start(0);
        assert_eq!(sent_payloads(&first), vec![vec![0x00, 0x00]]);
        // The headphones acknowledge (seq 1), but never reply.
        let ack = [0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C];
        assert!(c.receive(&ack, 1).is_empty());
        let retry = c.poll(101);
        assert!(
            !retry
                .iter()
                .any(|e| matches!(e, ClientEvent::RequestFailed { .. }))
        );
        assert_eq!(sent_payloads(&retry), vec![vec![0x00, 0x00]]);
        let ack0 = [0x3E, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x3C];
        assert!(c.receive(&ack0, 102).is_empty());
        let out = c.poll(202);
        assert!(out.contains(&ClientEvent::RequestFailed {
            opcode: 0x00,
            outcome: Outcome::NoReply
        }));
        // Only then does the queue move on to the model name.
        assert_eq!(sent_payloads(&out), vec![vec![0x04, 0x01]]);
    }

    #[test]
    fn unanswered_request_is_reported_and_the_queue_moves_on() {
        let cfg = Config {
            ack_timeout_ms: 10,
            max_attempts: 1,
            reply_timeout_ms: 10,
        };
        let mut c = Client::new(cfg);
        c.start(0);
        let out = c.poll(10);
        assert!(out.contains(&ClientEvent::RequestFailed {
            opcode: 0x00,
            outcome: Outcome::NoAck
        }));
        // The next start-up request (model name) goes out.
        assert!(
            out.iter()
                .any(|e| matches!(e, ClientEvent::Send(w) if w[7..9] == [0x04, 0x01]))
        );
    }

    #[test]
    fn protocol_errors_carry_the_payload_bytes() {
        let mut c = Client::new(Config::default());
        c.start(0);
        // A battery reply that is one byte short, as a notification (seq 0).
        let frame = crate::Frame::new(crate::DataType::DataMdr, 0, vec![0x11, 0x00, 0x64]);
        let out = c.receive(&frame.encode(), 1);
        assert!(out.contains(&ClientEvent::ProtocolError(
            "opcode 0x11: expected 4 bytes, got 3 (payload 11 00 64)".into()
        )));
    }

    #[test]
    fn an_alert_answer_ahead_of_a_retry_does_not_take_its_count() {
        let mut c = idle_xm3_client();
        // Battery timed out and is back at the front with no retry left.
        c.queue.push_back(Request::Battery);
        c.retries_override = Some((Request::Battery, 0));
        let answer = Request::AnswerAlert {
            message: 0x01,
            yes: true,
        };
        c.command(answer, 0);
        assert_eq!(c.in_flight, Some((answer, NO_REPLY_RETRIES)));
        assert_eq!(c.retries_override, Some((Request::Battery, 0)));
    }

    fn idle_xm3_client() -> Client {
        let mut c = Client::new(Config::default());
        // Not started: nothing queued, the channel is free.
        c.started = true;
        c
    }

    #[test]
    fn setting_change_is_sent_and_only_the_confirmation_changes_the_state() {
        let mut c = idle_xm3_client();
        let req = Request::SetNcAsm(crate::message::NcAsmSetting {
            mode: NcAsmMode::NoiseCancelling,
            wind_capable: true,
            level_when_off: 20,
        });
        let out = c.command(req, 0);
        assert_eq!(
            sent_payloads(&out),
            vec![vec![0x68, 0x02, 0x11, 0x02, 0x02, 0x01, 0x00, 0x00]]
        );
        assert_eq!(c.state().nc_asm, None);
        // ACK (seq 1), then the confirming notification as the headphones
        // would send it (seq 0).
        let ack = [0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C];
        c.receive(&ack, 1);
        let ntfy = crate::Frame::new(
            crate::DataType::DataMdr,
            0,
            vec![0x69, 0x02, 0x01, 0x02, 0x02, 0x01, 0x00, 0x00],
        );
        let out = c.receive(&ntfy.encode(), 2);
        assert!(out.contains(&ClientEvent::StateChanged));
        assert_eq!(c.state().nc_asm, Some(NcAsmMode::NoiseCancelling));
        assert_eq!(c.state().nc_three_way, Some(true));
        assert_eq!(c.state().ambient_level, Some(0));
    }

    /// The exchange captured on our XM3 on 2026-11-08 (over aptX): an
    /// equalizer change is answered by an alert, the app answers "no", and the
    /// headphones confirm the unchanged equalizer.
    #[test]
    fn equalizer_change_answered_by_an_alert() {
        let mut c = idle_xm3_client();
        let frame =
            |seq, p: &[u8]| crate::Frame::new(crate::DataType::DataMdr, seq, p.to_vec()).encode();
        let out = c.command(Request::SetEqPreset(0x16), 0);
        assert_eq!(sent_payloads(&out), vec![vec![0x58, 0x01, 0x16, 0x00]]);
        // The ACK completes the change; the read-back goes out.
        let out = c.receive(&[0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C], 1);
        assert_eq!(sent_payloads(&out), vec![vec![0x56, 0x01]]);
        // The alert arrives while the read waits; then the read's ACK.
        let out = c.receive(&frame(1, &[0x99, 0x01, 0x01, 0x01]), 2);
        assert!(out.contains(&ClientEvent::Alert {
            message: 0x01,
            asks: true
        }));
        assert!(
            !out.iter()
                .any(|e| matches!(e, ClientEvent::RequestFailed { .. }))
        );
        c.receive(&[0x3E, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x3C], 3);
        let answer = Request::AnswerAlert {
            message: 0x01,
            yes: false,
        };
        let out = c.command(answer, 4);
        assert_eq!(sent_payloads(&out), vec![vec![0x98, 0x01, 0x01, 0x00]]);
        let out = c.receive(&[0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C], 5);
        assert!(
            !out.iter()
                .any(|e| matches!(e, ClientEvent::RequestFailed { .. }))
        );
        // The alert took the place of the read-back, so the equalizer is read
        // again after the answer.
        assert_eq!(sent_payloads(&out), vec![vec![0x56, 0x01]]);
        let out = c.receive(
            &frame(
                0,
                &[0x59, 0x01, 0x00, 0x06, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A, 0x0A],
            ),
            6,
        );
        assert!(out.contains(&ClientEvent::StateChanged));
        assert_eq!(c.state().equalizer.map(|e| e.preset), Some(0x00));
        // The codec notification after a "yes" is kept in the state.
        c.receive(&frame(1, &[0x1B, 0x00, 0x01]), 7);
        assert_eq!(c.state().codec, Some(0x01));
    }

    #[test]
    fn queued_changes_of_one_kind_collapse_to_the_latest() {
        let mut c = idle_xm3_client();
        let bands = |b| Request::SetEqBands {
            clear_bass: 0,
            bands: [b; 5],
        };
        // The first goes out at once; the next ones wait, and a change
        // replaces the one of its kind right before it.
        c.command(bands(1), 0);
        assert!(c.command(bands(2), 1).is_empty());
        assert!(c.command(bands(3), 2).is_empty());
        assert_eq!(
            c.queue.iter().copied().collect::<Vec<_>>(),
            vec![bands(3), Request::Equalizer]
        );
    }

    /// Audit of Knurl 2026-11-28, A4: "Copy to Custom 1" (preset, then its
    /// bands) followed at once by a Sony preset must not drop the first
    /// preset, or the bands land on the slot that was active before.
    #[test]
    fn a_preset_and_its_bands_stay_in_order() {
        let mut c = idle_xm3_client();
        let bands = Request::SetEqBands {
            clear_bass: 0,
            bands: [4; 5],
        };
        c.command(bands, 0); // goes out, keeps the channel busy
        assert!(c.command(Request::SetEqPreset(0xA1), 1).is_empty());
        assert!(c.command(bands, 2).is_empty());
        assert!(c.command(Request::SetEqPreset(0x10), 3).is_empty());
        assert_eq!(
            c.queue.iter().copied().collect::<Vec<_>>(),
            vec![
                Request::SetEqPreset(0xA1),
                bands,
                Request::SetEqPreset(0x10),
                Request::Equalizer
            ]
        );
    }

    /// Our XM3 on 2026-11-08: new bands while the preset was already Manual
    /// got only an ACK, no `0x59`. The change completes on the ACK and the
    /// read-back reports the values, even when nothing changed.
    #[test]
    fn equalizer_change_without_notification_is_read_back() {
        let mut c = idle_xm3_client();
        let frame =
            |seq, p: &[u8]| crate::Frame::new(crate::DataType::DataMdr, seq, p.to_vec()).encode();
        let req = Request::SetEqBands {
            clear_bass: -5,
            bands: [9, 4, -5, 8, -7],
        };
        let out = c.command(req, 0);
        assert_eq!(
            sent_payloads(&out),
            vec![vec![
                0x58, 0x01, 0xFF, 0x06, 0x05, 0x13, 0x0E, 0x05, 0x12, 0x03
            ]]
        );
        let out = c.receive(&[0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C], 1);
        assert_eq!(sent_payloads(&out), vec![vec![0x56, 0x01]]);
        // No notification, and still nothing failed long after the ACK.
        let out = c.poll(20_000);
        assert!(
            !out.iter()
                .any(|e| matches!(e, ClientEvent::RequestFailed { .. }))
        );
        let reply = [0x57, 0x01, 0xA0, 0x06, 0x05, 0x13, 0x0E, 0x05, 0x12, 0x03];
        let out = c.receive(&frame(1, &reply), 20_001);
        assert!(out.contains(&ClientEvent::StateChanged));
        let eq = c.state().equalizer.expect("read back");
        assert_eq!(
            (eq.preset, eq.clear_bass, eq.bands),
            (0xA0, -5, [9, 4, -5, 8, -7])
        );
        // The same values again still tell the window.
        c.receive(
            &[0x3E, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x3C],
            20_002,
        );
        c.command(req, 20_003);
        c.receive(
            &[0x3E, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x02, 0x3C],
            20_004,
        );
        let out = c.receive(&frame(0, &reply), 20_005);
        assert!(out.contains(&ClientEvent::StateChanged));
    }
}
