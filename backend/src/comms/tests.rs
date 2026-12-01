use super::*;

#[test]
fn encode_decode_i2c_slot_roundtrip() {
    let raw = encode_i2c_slot(I2C_KIND_DATA, I2C_FLAG_START, 7, 0, 99, b"hello");
    let decoded = decode_i2c_slot(&raw).unwrap().unwrap();
    assert_eq!(decoded.kind, I2C_KIND_DATA);
    assert_eq!(decoded.flags, I2C_FLAG_START);
    assert_eq!(decoded.transfer_id, 7);
    assert_eq!(decoded.offset, 0);
    assert_eq!(decoded.total_len, 99);
    assert_eq!(decoded.data, b"hello");
}

#[test]
fn i2c_rx_assembly_reassembles_multislot_transfer() {
    let first = decode_i2c_slot(&encode_i2c_slot(
        I2C_KIND_DATA,
        I2C_FLAG_START,
        11,
        0,
        20,
        b"abcdefghijklmn",
    ))
    .unwrap()
    .unwrap();
    let second = decode_i2c_slot(&encode_i2c_slot(
        I2C_KIND_DATA,
        I2C_FLAG_END,
        11,
        14,
        20,
        b"opqrst",
    ))
    .unwrap()
    .unwrap();

    let mut assembly = I2cRxAssembly::new(&first).unwrap();
    let payload = assembly.push(&second).unwrap().unwrap();
    assert_eq!(payload, b"abcdefghijklmnopqrst");
}

#[test]
fn i2c_rx_assembly_timeout_tracks_slot_activity_not_total_duration() {
    let first = decode_i2c_slot(&encode_i2c_slot(
        I2C_KIND_DATA,
        I2C_FLAG_START,
        19,
        0,
        28,
        b"abcdefghijklmn",
    ))
    .unwrap()
    .unwrap();
    let second = decode_i2c_slot(&encode_i2c_slot(
        I2C_KIND_DATA,
        0,
        19,
        14,
        28,
        b"opqrstuvwxyz12",
    ))
    .unwrap()
    .unwrap();

    let mut assembly = I2cRxAssembly::new(&first).unwrap();
    let old_start = Instant::now() - I2C_PARTIAL_PACKET_TIMEOUT * 4;
    assembly.last_activity_at = old_start;
    let active_now = Instant::now();
    assert!(assembly.push_at(&second, active_now).unwrap().is_none());
    assert!(
        !assembly.inactive_at(active_now + I2C_PARTIAL_PACKET_TIMEOUT - Duration::from_millis(1))
    );
    assert!(assembly.inactive_at(active_now + I2C_PARTIAL_PACKET_TIMEOUT));
}

#[test]
fn timed_out_i2c_read_is_treated_as_idle() {
    let err = std::io::Error::from_raw_os_error(libc::ETIMEDOUT);
    assert!(is_i2c_idle_read_error(&err));
}

#[test]
fn pico_i2c_data_payload_uses_the_common_link_envelope() {
    let payload = b"sedsnet";
    let framed = build_raw_uart_frame(payload).unwrap();
    assert_eq!(&framed[..4], &[0xA5, 0x5A, 7, 0]);
    let (kind, decoded) = parse_link_frame(&framed).unwrap();
    assert_eq!(kind, (RAW_UART_FRAME_SYNC_0, RAW_UART_FRAME_SYNC_1));
    assert_eq!(decoded, payload);
}

#[test]
fn a_readonly_board_query_is_admitted_as_an_ordinary_frame() {
    crate::telemetry_schema::initialize().unwrap();
    let request = |operation: u8| {
        let mut wire = [0u8; 32];
        wire[0] = 1;
        wire[1] = operation;
        serialize::pack_packet(
            &Packet::new(
                crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST"),
                &[crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER")],
                "GS",
                1_800_000_000_000,
                std::sync::Arc::from(&wire[..]),
            )
            .unwrap(),
        )
        .to_vec()
    };
    let query = request(0);
    assert!(is_readonly_board_query(&query));
    assert!(!closes_radio_packet_batch(255, &query));
    assert!(radio_batch_control_contract(255, &query).is_none());
    // RECOVER, RESYNC and RESET_ANY keep the control path.
    for operation in 1..=3 {
        let op = request(operation);
        assert!(!is_readonly_board_query(&op), "operation {operation}");
        let ty = crate::telemetry_schema::data_type("BOARD_RECOVERY_REQUEST");
        assert_eq!(
            closes_radio_packet_batch(255, &op),
            sedsnet::is_reliable_type(ty) && sedsnet::message_priority(ty) >= 16,
            "operation {operation}"
        );
    }
}
