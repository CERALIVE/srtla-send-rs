use super::*;
use crate::net::{SourceIpBinder, StubResolver};

#[tokio::test]
async fn missing_receiver_family_keeps_the_only_socket() {
    let remote = "127.0.0.1:40001".parse().unwrap();
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let mut links = create_connections_from_ips(
        &["127.0.0.1".parse().unwrap()],
        &[],
        &[remote],
        "host",
        40001,
        &binder,
        &mut io,
    )
    .await;
    assert_eq!(links.len(), 1);
    let id = links[0].conn_id;
    let generation = io[&id].socket.generation();
    let resolver = StubResolver::new(vec![Some(vec![remote])]);
    apply_connection_changes(
        &mut links,
        &mut io,
        &[UplinkSpec::unmapped("::1".parse().unwrap())],
        "host",
        40001,
        &mut None,
        &mut SequenceTracker::new(),
        &binder,
        &*resolver,
        &mut SrtlaRegistrationManager::new(),
    )
    .await;
    assert_eq!(resolver.calls(), 1);
    assert!(io.contains_key(&id));
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].conn_id, id);
    assert_eq!(io[&id].socket.generation(), generation);
    assert_eq!(io[&id].remote, remote);
}

#[tokio::test]
async fn failed_replacement_bind_preserves_order_ownership_and_queued_data() {
    struct Refuse(Arc<AtomicU64>);
    impl UplinkBinder for Refuse {
        fn bind(&self, _: &socket2::Socket, ip: IpAddr) -> Result<()> {
            assert_eq!(ip, IpAddr::from([127, 0, 0, 3]));
            self.0.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("deliberate replacement bind failure")
        }
    }

    let receiver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let remote = receiver.local_addr().unwrap();
    let other = SocketAddr::new("::1".parse().unwrap(), remote.port());
    let binder: Arc<dyn UplinkBinder> = Arc::new(SourceIpBinder);
    let mut io = ConnIoMap::new();
    let mut links = create_connections_from_ips(
        &[remote.ip(), other.ip()],
        &[3, 7],
        &[remote, other],
        "host",
        remote.port(),
        &binder,
        &mut io,
    )
    .await;
    assert_eq!(links.len(), 2);
    let now = now_ms();
    links[0].on_registered(now);
    let mut reg = SrtlaRegistrationManager::new();
    reg.arm_reg3_gate(links[1].conn_id);
    let mut tracker = SequenceTracker::new();
    let mut selected = Some(0);
    let frame = [0_u8; 1316];
    links[0].queue_data_packet(&frame, Some(0), now);
    tracker.insert(0, links[0].conn_id, now);
    tracker.insert(1, links[1].conn_id, now);
    let snapshot = |links: &[SrtlaConnection], io: &ConnIoMap| {
        links
            .iter()
            .map(|c| {
                let socket = &io[&c.conn_id];
                (
                    c.conn_id,
                    c.connected,
                    c.link_weight,
                    c.srtla_ack_epoch(),
                    socket.socket.generation(),
                    socket.spec.clone(),
                    socket.remote,
                    c.data_packets_queued_total(),
                    c.telemetry(now).bytes_sent_total,
                )
            })
            .collect::<Vec<_>>()
    };
    let before = snapshot(&links, &io);
    assert_eq!(before[0].6, remote);
    assert_eq!(before[1].6, other);
    assert_eq!(before[0].8, frame.len() as u64);
    let incumbent = io[&before[0].0].socket.get_ref().local_addr().unwrap();
    assert_ne!(incumbent.port(), 0);
    let attempts = Arc::new(AtomicU64::new(0));
    let reject: Arc<dyn UplinkBinder> = Arc::new(Refuse(attempts.clone()));
    let resolver = StubResolver::new(vec![]);
    apply_connection_changes(
        &mut links,
        &mut io,
        &[UplinkSpec::unmapped(IpAddr::from([127, 0, 0, 3]))],
        "host",
        remote.port(),
        &mut selected,
        &mut tracker,
        &reject,
        &*resolver,
        &mut reg,
    )
    .await;
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(resolver.calls(), 0);
    assert_eq!(io.len(), 2);
    assert_eq!(snapshot(&links, &io), before);
    assert_eq!(selected, Some(0));
    assert_eq!(tracker.get(0, now), Some(links[0].conn_id));
    assert_eq!(tracker.get(1, now), Some(links[1].conn_id));
    assert!(reg.is_awaiting_reg3(links[1].conn_id));
    assert_eq!(links[0].batch_sender.queued_count(), 1);
    assert_eq!(links[0].in_flight_packets, 0);
    crate::sender::flush_all_batches(&mut links, &mut io, &mut tracker).await;
    let mut buf = [0; 1500];
    let (len, from) = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        receiver.recv_from(&mut buf),
    )
    .await
    .expect("incumbent lost queued DATA")
    .unwrap();
    assert_eq!(from.ip(), remote.ip());
    assert_eq!(from, incumbent);
    assert_eq!(&buf[..len], frame.as_slice());
    assert_eq!(
        links[0].telemetry(now_ms()).bytes_sent_total,
        frame.len() as u64
    );

    // Check the kernel queue directly, independent of cached Tokio readiness.
    let receiver = receiver.into_std().unwrap();
    let empty = || {
        assert_eq!(
            receiver.recv_from(&mut [0; 1500]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    };
    empty();
    crate::sender::flush_all_batches(&mut links, &mut io, &mut tracker).await;
    empty();

    // The helper's explicit clear is not an unsuccessful replacement.
    apply_connection_changes(
        &mut links,
        &mut io,
        &[],
        "host",
        remote.port(),
        &mut selected,
        &mut tracker,
        &binder,
        &*resolver,
        &mut reg,
    )
    .await;
    assert!(links.is_empty() && io.is_empty());
    assert_eq!(selected, None);
    assert_eq!(tracker.get(0, now), None);
    assert_eq!(tracker.get(1, now), None);
    assert!(!reg.is_awaiting_reg3(before[1].0));
}
