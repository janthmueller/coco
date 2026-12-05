use super::*;
use wire::{MAX_FRAME_TEST_BYTES, eof, read, write};

#[tokio::test]
async fn commands_are_closed_framed_and_bounded() {
    let mut generic = BufReader::new(&b"{\"method\":\"turn.start\",\"params\":{}}\n"[..]);
    assert!(read::<Request>(&mut generic).await.is_err());
    let mut incomplete = BufReader::new(&b"{}"[..]);
    assert!(read::<Request>(&mut incomplete).await.is_err());
    let big = vec![b' '; MAX_FRAME_TEST_BYTES + 2];
    let mut oversized = BufReader::new(big.as_slice());
    assert!(read::<Request>(&mut oversized).await.is_err());
    let mut valid =
        b"{\"kind\":\"hello\",\"nonce\":\"a9626847-c0c2-4e60-8db7-1e476a4edc50\"}\ntrailer"
            .as_slice();
    assert!(matches!(
        read::<Request>(&mut valid).await.unwrap(),
        Request::Hello { .. }
    ));
    assert!(eof(&mut valid).await.is_err());
}

#[tokio::test]
async fn upload_metadata_is_valid_only_after_the_opening_frame() {
    let operation = Operation::Prepare {
        request: TransferPeerPreparation {
            transfer_id: Uuid::new_v4(),
            sha256: "0".repeat(64),
            workspace: "test/fixture".into(),
            anchor: "1".repeat(40),
        },
        size: 1,
    };
    let mut frame = Vec::new();
    write(&mut frame, &operation).await.unwrap();
    assert!(read::<Request>(&mut frame.as_slice()).await.is_err());
    assert!(matches!(
        read::<Operation>(&mut frame.as_slice()).await.unwrap(),
        Operation::Prepare { size: 1, .. }
    ));
}
