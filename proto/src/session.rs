//! Transport-agnostic Protocol v26 host session state machine.
//!
//! Runs the exact same preamble exchange, X25519/Ed25519 three-flight handshake, pairing approval
//! flow, AES-256-GCM sealing/opening, replay window, and Reed-Solomon FEC media packetization as
//! [`crate::link`], operating purely on byte buffers so bare-metal hosts (such as CranOS's kernel
//! network stack) speak Protocol v26 directly without OS sockets or a Linux network stack.

use crate::{
    fec::ParityController,
    identity::{random_bytes, Identity, KEY_LEN},
    media::{FrameMeta, FrameSender, SendStats, HEADER_LEN},
    message::{
        host_preamble, parse_client_preamble, ClientCaps, ClientDatagram, ClientMsg, HostDatagram,
        HostMsg, MediaPlan, RejectReason, StreamParams, Welcome, CLIENT_PREAMBLE_LEN,
        HOST_PREAMBLE_LEN,
    },
    secure::{
        approval_code, approval_commit, derive, sign_as_host, transcript_hash, verify_client,
        Channels, ClientAuth, Ephemeral, HostHello, Role, CLIENT_HELLO_LEN, OVERHEAD,
    },
    wire::{
        decode, encode, Error, PacketBuf, KIND_CONTROL, KIND_DATAGRAM, KIND_HANDSHAKE,
        MAX_TCP_PACKET,
    },
    MTU, PROTOCOL_VERSION,
};
use serde::Serialize;

/// Maximum unauthenticated handshake packet size (matches [`crate::link`]).
const HANDSHAKE_PACKET_LIMIT: usize = 64 << 10;

/// Transport plan selected by the host when accepting an authenticated client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionMediaMode {
    /// Media and datagrams travel over sealed UDP with Reed-Solomon parity on `udp_port`.
    Udp { udp_port: u16 },
    /// Large media units travel over TCP without parity while datagrams stay on UDP `udp_port`.
    Hybrid { udp_port: u16 },
    /// Control, media and datagrams all travel over the sealed TCP stream.
    Tcp,
}

/// High-level events emitted by [`HostSessionCore`] as TCP and UDP bytes arrive.
#[derive(Debug)]
pub enum HostSessionEvent {
    /// Client proved its Ed25519 identity key and sent capabilities. Caller decides whether to
    /// call [`HostSessionCore::start_approval`], [`HostSessionCore::accept`], or
    /// [`HostSessionCore::reject`].
    Authenticated {
        client_key: [u8; KEY_LEN],
        caps: ClientCaps,
    },
    /// Pairing exchange completed; display `code` on the host and call
    /// [`HostSessionCore::accept`] or [`HostSessionCore::reject`].
    ApprovalCode {
        client_key: [u8; KEY_LEN],
        code: u32,
    },
    /// Media path is ready (`HostMsg::MediaReady` was emitted). For UDP/Hybrid, the client's
    /// authenticated UDP hello arrived and `udp_peer_learned` is true.
    MediaReady,
    /// Decoded sealed TCP control message from the client.
    Control(ClientMsg),
    /// Decoded sealed datagram (from UDP or TCP fallback).
    Datagram(ClientDatagram),
}

enum State {
    AwaitPreamble,
    AwaitClientHello {
        client_pre: [u8; CLIENT_PREAMBLE_LEN],
        host_pre: [u8; HOST_PREAMBLE_LEN],
    },
    AwaitClientAuth {
        channels: Channels,
        transcript: [u8; 32],
    },
    AwaitClientCaps {
        channels: Channels,
        transcript: [u8; 32],
        client_key: [u8; KEY_LEN],
    },
    PendingDecision {
        channels: Channels,
        transcript: [u8; 32],
        client_key: [u8; KEY_LEN],
        caps: ClientCaps,
    },
    AwaitPairNonce {
        channels: Channels,
        transcript: [u8; 32],
        client_key: [u8; KEY_LEN],
        caps: ClientCaps,
        host_nonce: [u8; KEY_LEN],
    },
    AwaitUdpHello {
        channels: Channels,
        sender: FrameSender,
        client_key: [u8; KEY_LEN],
        session: u64,
        media: MediaPlan,
    },
    Running {
        channels: Channels,
        sender: FrameSender,
        client_key: [u8; KEY_LEN],
        session: u64,
        media: MediaPlan,
    },
    Closed,
}

/// Pure byte-stream Protocol v26 host session.
pub struct HostSessionCore {
    identity: Identity,
    allow_cable: bool,
    state: State,
    tcp_rx_buf: Vec<u8>,
    packet: PacketBuf,
}

impl HostSessionCore {
    /// Creates a new host session expecting a client's Protocol v26 preamble.
    pub fn new(identity: Identity, allow_cable: bool) -> Self {
        Self {
            identity,
            allow_cable,
            state: State::AwaitPreamble,
            tcp_rx_buf: Vec::with_capacity(4096),
            packet: PacketBuf::new(),
        }
    }

    /// Returns the authenticated client's Ed25519 public key once Flight 3 passes.
    pub fn client_key(&self) -> Option<[u8; KEY_LEN]> {
        match &self.state {
            State::AwaitClientCaps { client_key, .. }
            | State::PendingDecision { client_key, .. }
            | State::AwaitPairNonce { client_key, .. }
            | State::AwaitUdpHello { client_key, .. }
            | State::Running { client_key, .. } => Some(*client_key),
            _ => None,
        }
    }

    /// Returns the active session identifier once accepted.
    pub fn session_id(&self) -> Option<u64> {
        match &self.state {
            State::AwaitUdpHello { session, .. } | State::Running { session, .. } => Some(*session),
            _ => None,
        }
    }

    /// Returns true once `HostMsg::MediaReady` has been emitted and streaming is active.
    pub fn is_running(&self) -> bool {
        matches!(self.state, State::Running { .. })
    }

    /// Feeds incoming TCP bytes and appends any outgoing TCP response bytes to `out_tcp`.
    pub fn feed_tcp(
        &mut self,
        bytes: &[u8],
        out_tcp: &mut Vec<u8>,
    ) -> Result<Vec<HostSessionEvent>, Error> {
        if matches!(self.state, State::Closed) {
            return Err(Error::Closed);
        }
        if !bytes.is_empty() {
            self.tcp_rx_buf.extend_from_slice(bytes);
        }
        let mut events = Vec::new();
        loop {
            match &mut self.state {
                State::AwaitPreamble => {
                    if self.tcp_rx_buf.len() < CLIENT_PREAMBLE_LEN {
                        break;
                    }
                    let client_pre: [u8; CLIENT_PREAMBLE_LEN] =
                        self.tcp_rx_buf[..CLIENT_PREAMBLE_LEN].try_into().unwrap();
                    self.tcp_rx_buf.drain(..CLIENT_PREAMBLE_LEN);
                    let theirs = parse_client_preamble(&client_pre)?;
                    let host_pre = host_preamble(PROTOCOL_VERSION, self.allow_cable);
                    out_tcp.extend_from_slice(&host_pre);
                    if theirs != PROTOCOL_VERSION {
                        self.state = State::Closed;
                        return Err(Error::Version {
                            ours: PROTOCOL_VERSION,
                            theirs,
                        });
                    }
                    self.state = State::AwaitClientHello {
                        client_pre,
                        host_pre,
                    };
                }
                State::AwaitClientHello {
                    client_pre,
                    host_pre,
                } => {
                    let Some(frame) = pop_tcp_frame(&mut self.tcp_rx_buf, 1 + CLIENT_HELLO_LEN)?
                    else {
                        break;
                    };
                    let client_fresh: [u8; KEY_LEN] = match frame.split_first() {
                        Some((&KIND_HANDSHAKE, body)) if body.len() == CLIENT_HELLO_LEN => {
                            body.try_into().expect("checked length")
                        }
                        _ => {
                            self.state = State::Closed;
                            return Err(Error::Unexpected("expected client ephemeral flight"));
                        }
                    };
                    let fresh = Ephemeral::new()?;
                    let host_key = self.identity.public_key();
                    let transcript = transcript_hash(
                        client_pre,
                        host_pre,
                        &client_fresh,
                        &fresh.public(),
                        &host_key,
                    );
                    let hello = HostHello {
                        ephemeral: fresh.public(),
                        key: host_key,
                        signature: sign_as_host(&self.identity, &transcript),
                    };
                    push_flight(out_tcp, &hello.to_bytes());
                    let shared = fresh.agree(&client_fresh)?;
                    let channels = derive(Role::Host, &shared, &transcript);
                    self.state = State::AwaitClientAuth {
                        channels,
                        transcript,
                    };
                }
                State::AwaitClientAuth { .. } => {
                    let Some(mut frame) =
                        pop_tcp_frame(&mut self.tcp_rx_buf, HANDSHAKE_PACKET_LIMIT)?
                    else {
                        break;
                    };
                    let State::AwaitClientAuth {
                        mut channels,
                        transcript,
                    } = core::mem::replace(&mut self.state, State::Closed)
                    else {
                        unreachable!();
                    };
                    let auth = match channels.tcp_rx.open(&mut frame)?.split_first() {
                        Some((&KIND_HANDSHAKE, body)) => ClientAuth::parse(body)?,
                        _ => return Err(Error::Unexpected("expected the client's key")),
                    };
                    if !verify_client(&auth.key, &transcript, &auth.signature) {
                        return Err(Error::Crypto("the client does not hold the key that it claims"));
                    }
                    self.state = State::AwaitClientCaps {
                        channels,
                        transcript,
                        client_key: auth.key,
                    };
                }
                State::AwaitClientCaps { .. } => {
                    let Some(mut frame) =
                        pop_tcp_frame(&mut self.tcp_rx_buf, HANDSHAKE_PACKET_LIMIT)?
                    else {
                        break;
                    };
                    let State::AwaitClientCaps {
                        mut channels,
                        transcript,
                        client_key,
                    } = core::mem::replace(&mut self.state, State::Closed)
                    else {
                        unreachable!();
                    };
                    let caps = match channels.tcp_rx.open(&mut frame)?.split_first() {
                        Some((&KIND_CONTROL, body)) => match decode::<ClientMsg>(body)? {
                            ClientMsg::Hello(caps) => caps,
                            _ => {
                                return Err(Error::Unexpected(
                                    "the client's first message is not Hello",
                                ));
                            }
                        },
                        _ => return Err(Error::Unexpected("expected Hello control message")),
                    };
                    self.state = State::PendingDecision {
                        channels,
                        transcript,
                        client_key,
                        caps: caps.clone(),
                    };
                    events.push(HostSessionEvent::Authenticated { client_key, caps });
                    break;
                }
                State::AwaitPairNonce { .. } => {
                    let Some(mut frame) =
                        pop_tcp_frame(&mut self.tcp_rx_buf, HANDSHAKE_PACKET_LIMIT)?
                    else {
                        break;
                    };
                    let State::AwaitPairNonce {
                        mut channels,
                        transcript,
                        client_key,
                        caps,
                        host_nonce,
                    } = core::mem::replace(&mut self.state, State::Closed)
                    else {
                        unreachable!();
                    };
                    let client_nonce = match channels.tcp_rx.open(&mut frame)?.split_first() {
                        Some((&KIND_CONTROL, body)) => match decode::<ClientMsg>(body)? {
                            ClientMsg::PairNonce(n) => n,
                            _ => {
                                return Err(Error::Unexpected(
                                    "expected the client's number for the approval code",
                                ));
                            }
                        },
                        _ => return Err(Error::Unexpected("expected PairNonce control message")),
                    };
                    seal_tcp_control(
                        &mut self.packet,
                        &mut channels.tcp_tx,
                        &HostMsg::PairReveal(host_nonce),
                        out_tcp,
                    )?;
                    let code = approval_code(&transcript, &client_key, &host_nonce, &client_nonce);
                    self.state = State::PendingDecision {
                        channels,
                        transcript,
                        client_key,
                        caps,
                    };
                    events.push(HostSessionEvent::ApprovalCode { client_key, code });
                    break;
                }
                State::PendingDecision { .. } => break,
                State::AwaitUdpHello { channels, .. } | State::Running { channels, .. } => {
                    let Some(mut frame) = pop_tcp_frame(&mut self.tcp_rx_buf, MAX_TCP_PACKET)?
                    else {
                        break;
                    };
                    let content = channels.tcp_rx.open(&mut frame)?;
                    match content.split_first() {
                        Some((&KIND_CONTROL, body)) => {
                            let msg = decode::<ClientMsg>(body)?;
                            events.push(HostSessionEvent::Control(msg));
                        }
                        Some((&KIND_DATAGRAM, body)) => {
                            let dg = decode::<ClientDatagram>(body)?;
                            events.push(HostSessionEvent::Datagram(dg));
                        }
                        _ => {
                            self.state = State::Closed;
                            return Err(Error::Malformed("unknown TCP packet kind"));
                        }
                    }
                }
                State::Closed => break,
            }
        }
        Ok(events)
    }

    /// Starts the pairing approval exchange for an unpaired client.
    pub fn start_approval(&mut self, host_name: &str, out_tcp: &mut Vec<u8>) -> Result<(), Error> {
        let State::PendingDecision {
            mut channels,
            transcript,
            client_key,
            caps,
        } = core::mem::replace(&mut self.state, State::Closed)
        else {
            return Err(Error::Unexpected("session is not awaiting a pairing decision"));
        };
        let host_nonce = random_bytes()?;
        let commit = approval_commit(&host_nonce, &transcript, &client_key);
        seal_tcp_control(
            &mut self.packet,
            &mut channels.tcp_tx,
            &HostMsg::AwaitApproval {
                host_name: host_name.to_owned(),
                commit,
            },
            out_tcp,
        )?;
        self.state = State::AwaitPairNonce {
            channels,
            transcript,
            client_key,
            caps,
            host_nonce,
        };
        Ok(())
    }

    /// Rejects a pending client and closes the session.
    pub fn reject(&mut self, reason: RejectReason, out_tcp: &mut Vec<u8>) {
        let prev = core::mem::replace(&mut self.state, State::Closed);
        if let State::PendingDecision { mut channels, .. }
        | State::AwaitPairNonce { mut channels, .. } = prev
        {
            let _ = seal_tcp_control(
                &mut self.packet,
                &mut channels.tcp_tx,
                &HostMsg::Reject(reason),
                out_tcp,
            );
        }
    }

    /// Accepts an authenticated client, sends `HostMsg::Welcome`, and either emits
    /// `HostMsg::MediaReady` immediately (TCP mode) or waits for the client's authenticated UDP
    /// hello via [`HostSessionCore::feed_udp`].
    pub fn accept(
        &mut self,
        stream: StreamParams,
        mode: SessionMediaMode,
        shard_len: usize,
        out_tcp: &mut Vec<u8>,
    ) -> Result<bool, Error> {
        let State::PendingDecision {
            mut channels,
            client_key,
            ..
        } = core::mem::replace(&mut self.state, State::Closed)
        else {
            return Err(Error::Unexpected("session is not awaiting acceptance"));
        };
        if matches!(mode, SessionMediaMode::Udp { .. })
            && shard_len + HEADER_LEN + OVERHEAD > MTU
        {
            return Err(Error::TooLarge(shard_len + HEADER_LEN + OVERHEAD));
        }
        let sender = FrameSender::new(shard_len)?;
        let session = u64::from_le_bytes(random_bytes()?[..8].try_into().expect("eight bytes"));
        let media = match mode {
            SessionMediaMode::Udp { udp_port } => MediaPlan::Udp { port: udp_port },
            SessionMediaMode::Hybrid { udp_port } => MediaPlan::Hybrid { port: udp_port },
            SessionMediaMode::Tcp => MediaPlan::Tcp,
        };
        let welcome = Welcome {
            session,
            stream,
            media,
            shard_len: shard_len as u16,
        };
        seal_tcp_control(
            &mut self.packet,
            &mut channels.tcp_tx,
            &HostMsg::Welcome(welcome),
            out_tcp,
        )?;
        match mode {
            SessionMediaMode::Tcp => {
                seal_tcp_control(
                    &mut self.packet,
                    &mut channels.tcp_tx,
                    &HostMsg::MediaReady,
                    out_tcp,
                )?;
                self.state = State::Running {
                    channels,
                    sender,
                    client_key,
                    session,
                    media,
                };
                Ok(true)
            }
            SessionMediaMode::Udp { .. } | SessionMediaMode::Hybrid { .. } => {
                self.state = State::AwaitUdpHello {
                    channels,
                    sender,
                    client_key,
                    session,
                    media,
                };
                Ok(false)
            }
        }
    }

    /// Processes one incoming sealed UDP datagram in place.
    ///
    /// Returns `Ok(Some(HostSessionEvent::MediaReady))` when the client's first authenticated
    /// `ClientDatagram::Hello` proves its UDP peer address (and appends `HostMsg::MediaReady` to
    /// `out_tcp`). Invalid or replayed datagrams return `Err(Error::Crypto(_))` without advancing
    /// the session state.
    pub fn feed_udp(
        &mut self,
        datagram: &mut [u8],
        out_tcp: &mut Vec<u8>,
    ) -> Result<Option<HostSessionEvent>, Error> {
        match &mut self.state {
            State::AwaitUdpHello { .. } => {
                let hello_matched = {
                    let State::AwaitUdpHello {
                        channels, session, ..
                    } = &mut self.state
                    else {
                        unreachable!();
                    };
                    let content = channels.udp_rx.open(datagram)?;
                    let dg = match content.split_first() {
                        Some((&KIND_DATAGRAM, body)) => decode::<ClientDatagram>(body)?,
                        _ => return Err(Error::Malformed("expected datagram over UDP")),
                    };
                    matches!(dg, ClientDatagram::Hello { session: s } if s == *session)
                };
                if !hello_matched {
                    return Ok(None);
                }
                let State::AwaitUdpHello {
                    mut channels,
                    sender,
                    client_key,
                    session,
                    media,
                    ..
                } = core::mem::replace(&mut self.state, State::Closed)
                else {
                    unreachable!();
                };
                seal_tcp_control(
                    &mut self.packet,
                    &mut channels.tcp_tx,
                    &HostMsg::MediaReady,
                    out_tcp,
                )?;
                self.state = State::Running {
                    channels,
                    sender,
                    client_key,
                    session,
                    media,
                };
                Ok(Some(HostSessionEvent::MediaReady))
            }
            State::Running { channels, .. } => {
                let content = channels.udp_rx.open(datagram)?;
                match content.split_first() {
                    Some((&KIND_DATAGRAM, body)) => {
                        Ok(Some(HostSessionEvent::Datagram(decode::<ClientDatagram>(body)?)))
                    }
                    _ => Err(Error::Malformed("expected datagram over UDP")),
                }
            }
            _ => Err(Error::Unexpected("UDP datagram before session accepted")),
        }
    }

    /// Seals and appends one `HostMsg` onto the outgoing TCP byte stream.
    pub fn send_control(&mut self, msg: &HostMsg, out_tcp: &mut Vec<u8>) -> Result<(), Error> {
        let channels = match &mut self.state {
            State::AwaitUdpHello { channels, .. } | State::Running { channels, .. } => channels,
            _ => return Err(Error::Closed),
        };
        seal_tcp_control(&mut self.packet, &mut channels.tcp_tx, msg, out_tcp)
    }

    /// Seals and emits one `HostDatagram` via UDP (if UDP/Hybrid active) or TCP fallback.
    pub fn send_datagram(
        &mut self,
        dg: &HostDatagram,
        out_tcp: &mut Vec<u8>,
        mut emit_udp: impl FnMut(&[u8]),
    ) -> Result<(), Error> {
        let State::Running {
            channels, media, ..
        } = &mut self.state
        else {
            return Err(Error::Closed);
        };
        encode(dg, self.packet.begin(KIND_DATAGRAM))?;
        match media {
            MediaPlan::Udp { .. } | MediaPlan::Hybrid { .. } => {
                channels.udp_tx.seal(&mut self.packet)?;
                emit_udp(self.packet.datagram());
            }
            MediaPlan::Tcp => {
                let record = channels.tcp_tx.seal(&mut self.packet)?;
                out_tcp.extend_from_slice(record);
            }
        }
        Ok(())
    }

    /// Packetizes, adds Reed-Solomon parity (UDP mode), seals and emits one encoded frame slice.
    pub fn send_unit(
        &mut self,
        meta: &FrameMeta,
        payload: &[u8],
        parity: &ParityController,
        out_tcp: &mut Vec<u8>,
        mut emit_udp: impl FnMut(&[u8]),
    ) -> Result<SendStats, Error> {
        let State::Running {
            channels,
            sender,
            media,
            ..
        } = &mut self.state
        else {
            return Err(Error::Closed);
        };
        match media {
            MediaPlan::Udp { .. } => sender.send_unit(
                meta,
                payload,
                |n| parity.parity_count(n),
                |pkt| {
                    channels.udp_tx.seal(pkt)?;
                    emit_udp(pkt.datagram());
                    Ok(())
                },
            ),
            MediaPlan::Hybrid { .. } | MediaPlan::Tcp => sender.send_unit(
                meta,
                payload,
                |_| 0,
                |pkt| {
                    let record = channels.tcp_tx.seal(pkt)?;
                    out_tcp.extend_from_slice(record);
                    Ok(())
                },
            ),
        }
    }
}

fn push_flight(out_tcp: &mut Vec<u8>, body: &[u8]) {
    let len = (1 + body.len()) as u32;
    out_tcp.extend_from_slice(&len.to_le_bytes());
    out_tcp.push(KIND_HANDSHAKE);
    out_tcp.extend_from_slice(body);
}

fn seal_tcp_control<T: Serialize>(
    packet: &mut PacketBuf,
    tx: &mut crate::secure::TcpTx,
    msg: &T,
    out_tcp: &mut Vec<u8>,
) -> Result<(), Error> {
    encode(msg, packet.begin(KIND_CONTROL))?;
    let record = tx.seal(packet)?;
    out_tcp.extend_from_slice(record);
    Ok(())
}

fn pop_tcp_frame(buf: &mut Vec<u8>, limit: usize) -> Result<Option<Vec<u8>>, Error> {
    if buf.len() < 4 {
        return Ok(None);
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    if len == 0 || len > limit.min(MAX_TCP_PACKET) {
        return Err(Error::Malformed("TCP packet length out of range"));
    }
    if buf.len() < 4 + len {
        return Ok(None);
    }
    let frame = buf[4..4 + len].to_vec();
    buf.drain(..4 + len);
    Ok(Some(frame))
}
