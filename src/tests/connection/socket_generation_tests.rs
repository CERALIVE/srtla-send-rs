//! A datagram queued by an uplink's previous socket must not count after the
//! socket was rebuilt, possibly toward another receiver address. The reader
//! tags every datagram with its socket's generation; the receive path drops
//! the ones from a retired socket.

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use smallvec::SmallVec;
    use srtla_core::registration::SrtlaRegistrationManager;
    use srtla_core::test_helpers::create_test_connection;
    use srtla_protocol::{SRTLA_TYPE_REG1, SRTLA_TYPE_REG3, SrtlaAck};
    use tokio::net::UdpSocket;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::config::DynamicConfig;
    use crate::sender::{ClientDedup, SequenceTracker, UplinkPacket, handle_uplink_packet};
    use crate::test_helpers::create_test_conn_io_map;

    #[tokio::test]
    async fn no_group_reply_uses_current_members_only_after_generation_validation() {
        let mut links = crate::test_helpers::create_test_connections(2).await;
        links[0].connected = false;
        links[1].connected = true;
        let id = links[0].conn_id;
        let mut io = create_test_conn_io_map(&links);
        let live = io[&id].socket.generation();
        let peer = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        peer.set_nonblocking(true).unwrap();
        io.get_mut(&id).unwrap().remote = peer.local_addr().unwrap();
        let mut reg = SrtlaRegistrationManager::new();
        let (tx, _rx) = unbounded_channel();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let config = DynamicConfig::new();
        let mut buf = [0; 1500];
        let reply = srtla_protocol::SRTLA_TYPE_REG_NGP.to_be_bytes();
        // A sibling just registered, then disappears before the next tick.
        for (generation, members) in [(live + 1, 0), (live, 1), (live, 0)] {
            if generation == live && members == 0 {
                let removed = links.pop().unwrap();
                io.remove(&removed.conn_id);
            }
            handle_uplink_packet(
                UplinkPacket {
                    conn_id: id,
                    generation,
                    bytes: SmallVec::from_slice_copy(&reply),
                },
                &mut links,
                &io,
                &mut reg,
                &tx,
                &mut ClientDedup::new(),
                None,
                &listener,
                &SequenceTracker::new(),
                &config.snapshot(),
                &config,
            )
            .await;
            if links.len() == 2 {
                assert_eq!(
                    peer.recv(&mut buf).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert_eq!(reg.pending_reg2_conn(), None);
            } else {
                assert_eq!(reg.pending_reg2_conn(), Some(id));
            }
            assert_eq!(reg.active_connections(), members);
        }
        // A completed send does not imply the loopback receiver is readable yet.
        let peer = UdpSocket::from_std(peer).unwrap();
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), peer.recv(&mut buf))
            .await
            .expect("no group start after the last member left")
            .unwrap();
        assert_eq!(n, srtla_protocol::SRTLA_TYPE_REG1_LEN);
        assert_eq!(buf[..2], SRTLA_TYPE_REG1.to_be_bytes());
    }

    #[tokio::test]
    async fn a_reg3_from_a_retired_socket_does_not_register_the_link() {
        let mut connections = vec![create_test_connection().await];
        connections[0].connected = false;
        let conn_id = connections[0].conn_id;
        let conn_io = create_test_conn_io_map(&connections);
        let live_generation = conn_io[&conn_id].socket.generation();
        let mut reg = SrtlaRegistrationManager::new();
        let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
        let mut dedup = ClientDedup::new();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let seq_tracker = SequenceTracker::new();
        let config = DynamicConfig::new();

        for (generation, registers) in [(live_generation + 1_000, false), (live_generation, true)] {
            // A REG2 went out on this link, so a REG3 for it is in phase.
            let _ = reg.build_reg2(conn_id);
            let packet = UplinkPacket {
                conn_id,
                generation,
                bytes: SmallVec::from_slice_copy(&SRTLA_TYPE_REG3.to_be_bytes()),
            };
            handle_uplink_packet(
                packet,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut dedup,
                None,
                &listener,
                &seq_tracker,
                &config.snapshot(),
                &config,
            )
            .await;
            assert_eq!(
                connections[0].connected, registers,
                "generation {generation} (live socket {live_generation})"
            );
        }
    }

    #[tokio::test]
    async fn an_srtla_ack_from_a_retired_socket_proves_nothing() {
        // The link registered on its new socket and has sent payload since.
        // An SRTLA ACK the old socket's reader queued must not count as the
        // new socket's delivery proof; the same ACK on the live socket does.
        let mut connections = vec![create_test_connection().await];
        let conn_id = connections[0].conn_id;
        let conn_io = create_test_conn_io_map(&connections);
        let live_generation = conn_io[&conn_id].socket.generation();
        let mut reg = SrtlaRegistrationManager::new();
        let (instant_tx, _instant_rx) = unbounded_channel::<(SocketAddr, SmallVec<u8, 64>)>();
        let mut dedup = ClientDedup::new();
        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let seq_tracker = SequenceTracker::new();
        let config = DynamicConfig::new();
        let now = srtla_core::utils::now_ms();
        for seq in 0..20u32 {
            let mut pkt = [0u8; 16];
            pkt[..4].copy_from_slice(&seq.to_be_bytes());
            connections[0].queue_data_packet(&pkt, Some(seq), now);
        }
        let _ = connections[0].take_batch(now);
        connections[0].last_ack_or_rtt_sample_ms = 1;
        let owed = connections[0].unproven_sends;
        assert!(owed > 0);

        // Sequences nobody's packet log holds, so only the arrival rule could
        // credit them.
        let acks: Vec<u32> = (10_000..10_010).collect();
        for (generation, proves) in [(live_generation + 1_000, false), (live_generation, true)] {
            let packet = UplinkPacket {
                conn_id,
                generation,
                bytes: SrtlaAck::encode(&acks),
            };
            handle_uplink_packet(
                packet,
                &mut connections,
                &conn_io,
                &mut reg,
                &instant_tx,
                &mut dedup,
                None,
                &listener,
                &seq_tracker,
                &config.snapshot(),
                &config,
            )
            .await;
            assert_eq!(
                connections[0].unproven_sends == 0,
                proves,
                "generation {generation} (live socket {live_generation})"
            );
            assert_eq!(connections[0].last_ack_or_rtt_sample_ms != 1, proves);
        }
    }
}
