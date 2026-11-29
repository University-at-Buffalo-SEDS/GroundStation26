use super::*;
fn mock_bus(socket: UnixStream) -> I2cComms {
    I2cComms {
        rx_budget_exhausted: false,
        protocol_version: 2,
        v2_ready: false,
        inner: None,
        simulated: Some(socket),
        side_id: None,
        addr: 0x55,
        chunk_delay: Duration::ZERO,
        initial_wait: Duration::ZERO,
        tx_transfer_id: 1,
        rx_assembly: None,
    }
}
#[test]
fn complete_packets_cross_variable_transactions_without_padding_or_batching() {
    for len in [1, 35, 128, 1024, i2c_packet::MAX_PAYLOAD] {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let fixture = vec![0xA5; len];
        let expected = fixture.clone();
        let server = std::thread::spawn(move || {
            let mut mailbox = i2c_packet::Mailbox::new();
            mailbox.stage(i2c_packet::DATA, &expected).unwrap();
            let mut data_writes = 0;
            let mut body_reads = 0;
            let mut read_lengths = Vec::new();
            loop {
                let mut op = [0; 1];
                if peer.read_exact(&mut op).is_err() {
                    break;
                }
                let mut length = [0; 2];
                peer.read_exact(&mut length).unwrap();
                let n = u16::from_le_bytes(length) as usize;
                match op[0] {
                    b'w' => {
                        let mut bytes = vec![0; n];
                        peer.read_exact(&mut bytes).unwrap();
                        if bytes != i2c_packet::SELECT {
                            assert_eq!(
                                i2c_packet::packet(&bytes).unwrap(),
                                (i2c_packet::DATA, &expected[..])
                            );
                            data_writes += 1;
                        }
                        peer.write_all(&[0]).unwrap();
                    }
                    b'r' => {
                        read_lengths.push(n);
                        let mut bytes = mailbox.header().to_vec();
                        if n > 4 {
                            bytes.extend_from_slice(mailbox.payload());
                            body_reads += 1;
                        }
                        assert_eq!(bytes.len(), n);
                        peer.write_all(&bytes).unwrap();
                        if n > 4 {
                            mailbox.complete_body(true);
                        }
                    }
                    _ => panic!("unexpected operation"),
                }
            }
            assert_eq!(data_writes, 1);
            assert_eq!(body_reads, 1);
            assert_eq!(read_lengths, vec![4, 4, 4 + len, 4]);
        });
        let mut bus = mock_bus(client);
        bus.write_v2(&fixture).unwrap();
        assert_eq!(bus.read_v2().unwrap(), Some(fixture));
        assert_eq!(bus.read_v2().unwrap(), None);
        drop(bus);
        server.join().unwrap();
    }
}
#[test]
fn legacy_peer_is_rejected_before_sending_data() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    let server = std::thread::spawn(move || {
        let mut select = [0; 7];
        peer.read_exact(&mut select).unwrap();
        assert_eq!(&select, &[b'w', 4, 0, 0xD2, 0, 0, 0]);
        peer.write_all(&[0]).unwrap();
        let mut read = [0; 3];
        peer.read_exact(&mut read).unwrap();
        peer.write_all(&[0x49, 0x32, 1, 1]).unwrap();
    });
    let mut bus = mock_bus(client);
    assert!(
        bus.write_v2(b"must not send")
            .unwrap_err()
            .to_string()
            .contains("firmware required")
    );
    assert!(!bus.v2_ready);
    server.join().unwrap();
}
