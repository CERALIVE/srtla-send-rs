//! Successful request receipts on installed socket generations, outside the data queue.

use std::collections::HashMap;
use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};

use smallvec::SmallVec;
use srtla_core::utils::now_ms;
use srtla_protocol::*;
use tokio::sync::Notify;

use super::uplink::ConnectionId;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Request {
    Probe,
    Reg1([u8; SRTLA_ID_LEN / 2]),
    Group([u8; SRTLA_ID_LEN]),
}

impl Request {
    fn matches(self, kind: u16, bytes: &[u8]) -> bool {
        match self {
            Self::Probe => kind == SRTLA_TYPE_REG_NGP,
            Self::Reg1(half) => {
                kind == SRTLA_TYPE_REG_ERR
                    || (kind == SRTLA_TYPE_REG2
                        && bytes.len() >= SRTLA_TYPE_REG2_LEN
                        && bytes.get(2..2 + half.len()) == Some(half.as_slice()))
            }
            Self::Group(_) => matches!(
                kind,
                SRTLA_TYPE_REG3 | SRTLA_TYPE_REG_ERR | SRTLA_TYPE_REG_NGP
            ),
        }
    }
}

pub(super) fn registration_frame(kind: u16) -> bool {
    matches!(
        kind,
        SRTLA_TYPE_REG2 | SRTLA_TYPE_REG3 | SRTLA_TYPE_REG_ERR | SRTLA_TYPE_REG_NGP
    )
}

pub(super) struct Reply {
    pub kind: u16,
    pub bytes: SmallVec<u8, SRTLA_TYPE_REG2_LEN>,
    pub at: u64,
    order: u64,
}

struct Receipt {
    request: Request,
    epoch: u64,
    until: u64,
    reply: Option<Reply>,
}

#[derive(Default)]
pub(super) struct Receipts {
    slots: HashMap<(ConnectionId, u64), Receipt>,
    echoes: HashMap<(ConnectionId, u64), Echo>,
    order: u64,
}

struct Echo {
    stamp: u64,
    sent_at: u64,
    published_at: Option<u64>,
}

impl Receipts {
    pub fn send(
        &mut self,
        key: (ConnectionId, u64),
        request: Request,
        at: u64,
        until: u64,
        send: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        if at >= until || self.slots.contains_key(&key) {
            return Ok(false);
        }
        send()?;
        self.order += 1;
        self.slots.insert(
            key,
            Receipt {
                request,
                epoch: self.order,
                until,
                reply: None,
            },
        );
        Ok(true)
    }

    pub fn epoch(&self, key: (ConnectionId, u64)) -> Option<u64> {
        self.slots
            .get(&key)
            .filter(|slot| slot.reply.is_none())
            .map(|slot| slot.epoch)
    }

    pub fn publish(
        &mut self,
        key: (ConnectionId, u64),
        epoch: Option<u64>,
        kind: u16,
        bytes: &[u8],
        clock: impl FnOnce() -> u64,
    ) -> bool {
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        if epoch != Some(slot.epoch) || slot.reply.is_some() || !slot.request.matches(kind, bytes) {
            return false;
        }
        let at = clock();
        if at >= slot.until {
            return false;
        }
        self.order += 1;
        slot.reply = Some(Reply {
            kind,
            at,
            order: self.order,
            bytes: SmallVec::from_slice_copy(&bytes[..bytes.len().min(SRTLA_TYPE_REG2_LEN)]),
        });
        true
    }

    pub fn pending(&self, key: (ConnectionId, u64)) -> bool {
        self.slots.contains_key(&key)
    }

    pub fn retain(&mut self, mut keep: impl FnMut((ConnectionId, u64), Request, u64) -> bool) {
        self.slots
            .retain(|key, slot| keep(*key, slot.request, slot.until));
    }

    pub fn retain_echoes(&mut self, mut keep: impl FnMut((ConnectionId, u64)) -> bool) {
        self.echoes.retain(|key, _| keep(*key));
    }

    pub fn expect_echo(&mut self, key: (ConnectionId, u64), stamp: u64, at: u64) {
        self.echoes.insert(
            key,
            Echo {
                stamp,
                sent_at: at,
                published_at: None,
            },
        );
    }

    fn publish_echo(&mut self, key: (ConnectionId, u64), bytes: &[u8]) {
        if let Some(echo) = self.echoes.get_mut(&key)
            && echo.published_at.is_none()
            && Keepalive::timestamp(bytes) == Some(echo.stamp)
        {
            echo.published_at = Some(now_ms());
        }
    }

    pub fn take_echo(&mut self, key: (ConnectionId, u64), budget: u64) -> Option<u64> {
        let echo = self.echoes.get(&key)?;
        let at = echo.published_at?;
        let sent_at = echo.sent_at;
        self.echoes.remove(&key);
        (at < sent_at.saturating_add(budget)).then_some(at)
    }

    pub fn take_replies(&mut self) -> SmallVec<(ConnectionId, Request, Reply), 4> {
        let mut replies = SmallVec::new();
        self.slots.retain(|(id, _), slot| {
            if let Some(reply) = slot.reply.take() {
                replies.push((*id, slot.request, reply));
                false
            } else {
                true
            }
        });
        replies.sort_unstable_by_key(|(_, _, reply)| reply.order);
        replies
    }
}

#[derive(Default)]
pub(super) struct PairInbox {
    state: Mutex<Receipts>,
    pub ready: Notify,
}

impl PairInbox {
    pub fn lock(&self) -> MutexGuard<'_, Receipts> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The nonblocking receive and publication share the arm/cut lock. No
    /// await or ordinary queue work occurs between the read and its receipt.
    pub fn receive(
        &self,
        key: (ConnectionId, u64),
        socket: &crate::net::BatchUdpSocket,
        cx: &mut std::task::Context<'_>,
        buffer: &mut crate::net::RecvMmsgBuffer,
    ) -> std::task::Poll<io::Result<usize>> {
        let mut slots = self.lock();
        let count = std::task::ready!(socket.poll_recv_batch_no_addr(cx, buffer))?;
        let epoch = slots.epoch(key);
        for bytes in buffer.iter_payloads() {
            slots.publish_echo(key, bytes);
            if let Some(kind) = ControlPacket::packet_type(bytes)
                && slots.publish(key, epoch, kind, bytes, now_ms)
            {
                self.ready.notify_one();
            }
        }
        std::task::Poll::Ready(Ok(count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_successful_writes_open_phases_and_retired_batch_tickets_stay_retired() {
        let mut state = Receipts::default();
        let first = (4, 10);
        let next = (4, 11);
        let ngp = SRTLA_TYPE_REG_NGP.to_be_bytes();
        assert_eq!(
            state
                .send(first, Request::Probe, 10, 20, || Err(
                    io::ErrorKind::WouldBlock.into()
                ))
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(state.epoch(first), None);
        assert!(
            state
                .send(first, Request::Probe, 10, 20, || Ok(()))
                .unwrap()
        );
        let old_batch = state.epoch(first);
        state.retain(|key, _, _| key != first);
        assert!(state.send(next, Request::Probe, 11, 21, || Ok(())).unwrap());
        assert!(!state.publish(next, old_batch, SRTLA_TYPE_REG_NGP, &ngp, || 12));
        assert!(state.publish(next, state.epoch(next), SRTLA_TYPE_REG_NGP, &ngp, || 13));
        let ready = state.take_replies();
        assert_eq!((ready.len(), ready[0].0, ready[0].2.at), (1, 4, 13));
    }

    #[test]
    fn first_phase_match_commits_once_in_publication_order_not_socket_order() {
        let mut state = Receipts::default();
        let a = (3, 11);
        let b = (7, 12);
        let ngp = SRTLA_TYPE_REG_NGP.to_be_bytes();
        assert!(state.send(a, Request::Probe, 10, 20, || Ok(())).unwrap());
        assert!(state.send(b, Request::Probe, 10, 20, || Ok(())).unwrap());
        let old = state.epoch(b);
        assert!(state.publish(b, old, SRTLA_TYPE_REG_NGP, &ngp, || 17));
        assert!(!state.publish(b, old, SRTLA_TYPE_REG_NGP, &ngp, || panic!(
            "duplicate published"
        )));
        assert!(state.publish(a, state.epoch(a), SRTLA_TYPE_REG_NGP, &ngp, || 19));
        assert_eq!(
            state
                .take_replies()
                .into_iter()
                .map(|(id, _, reply)| (id, reply.at))
                .collect::<Vec<_>>(),
            [(7, 17), (3, 19)]
        );
    }
}
