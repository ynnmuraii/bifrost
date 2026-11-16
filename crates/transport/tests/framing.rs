//! Stream framing checks use byte slices, not sockets or native input.

use protocol::frame::{encode_message, Channel};
use protocol::wire::Envelope;
use transport::{read_frame, TransportError};

#[tokio::test]
async fn consecutive_frames_keep_their_payloads_and_stream_boundary() {
    let first = Envelope {
        major: 1,
        seq: 7,
        connection_id: vec![3; 16],
        ..Envelope::default()
    };
    let second = Envelope {
        seq: 8,
        ..first.clone()
    };
    let mut bytes = encode_message(Channel::InputControl, &first).unwrap();
    bytes.extend(encode_message(Channel::InputControl, &second).unwrap());
    let mut reader = bytes.as_slice();
    assert_eq!(read_frame(&mut reader).await.unwrap(), first);
    assert_eq!(read_frame(&mut reader).await.unwrap(), second);
    assert!(reader.is_empty());
}

#[tokio::test]
async fn the_exact_frame_limit_accepts_unknown_protobuf_fields() {
    // major=1 followed by unknown bytes field 127 with a 65529-byte payload.
    // The complete protobuf body is exactly 65536 bytes.
    let mut bytes = vec![0, 1, 0, 0, 8, 1, 0xfa, 0x07, 0xf9, 0xff, 0x03];
    bytes.resize(4 + 65_536, 0);
    let actual = read_frame(&mut bytes.as_slice()).await.unwrap();
    assert_eq!(
        actual,
        Envelope {
            major: 1,
            ..Envelope::default()
        }
    );
}

#[tokio::test]
async fn invalid_lengths_are_rejected_before_reading_a_body() {
    for length in [0u32, 65_537, u32::MAX] {
        let prefix = length.to_be_bytes();
        let error = read_frame(&mut prefix.as_slice()).await.unwrap_err();
        assert!(matches!(error, TransportError::Protocol(_)));
    }
}

#[tokio::test]
async fn truncated_io_and_malformed_protobuf_remain_distinct_failures() {
    for mut bytes in [&[0, 0, 0][..], &[0, 0, 0, 2, 8][..]] {
        let error = read_frame(&mut bytes).await.unwrap_err();
        assert!(
            matches!(error, TransportError::Io(error) if error.kind() == std::io::ErrorKind::UnexpectedEof)
        );
    }
    let error = read_frame(&mut &[0, 0, 0, 1, 0][..]).await.unwrap_err();
    assert!(matches!(error, TransportError::Protocol(_)));
}
