//! Isolated costs for interpreting the loopback benchmark. No pass/fail timing limits.
use bytes::BytesMut;
use monarr_bt::{
    merkle::compute_piece_merkle_root,
    mse::Rc4Cipher,
    wire::{PeerMessage, BLOCK_SIZE},
};
use sha1::{Digest, Sha1};
use std::{hint::black_box, time::Instant};

fn measure(name: &str, mib: usize, mut run: impl FnMut()) {
    run();
    let start = Instant::now();
    for _ in 0..mib {
        run();
    }
    let elapsed = start.elapsed().as_secs_f64();
    eprintln!(
        "cost={name} mib={mib} seconds={elapsed:.6} mib_s={:.2}",
        mib as f64 / elapsed
    );
}

#[test]
#[ignore = "local CPU throughput, run in release mode"]
fn piece_costs() {
    let mut piece: Vec<u8> = (0..=255).cycle().take(1 << 20).collect();
    // Independent hashlib vectors over 1 MiB of repeating bytes 0..255.
    assert_eq!(
        hex::encode(Sha1::digest(&piece)),
        "ecfc8e86fdd83811f9cc9bf500993b63069923be"
    );
    assert_eq!(
        hex::encode(compute_piece_merkle_root(&piece, piece.len())),
        "c17b4b1161682d3eb3fcacf29f06caba35ccae3b6710c33dcab6255465db2076"
    );
    measure("sha1", 512, || {
        black_box(Sha1::digest(black_box(&piece)));
    });
    measure("v2_merkle", 512, || {
        black_box(compute_piece_merkle_root(black_box(&piece), piece.len()));
    });
    let mut cipher = Rc4Cipher::new_drop1024(b"local fixture");
    measure("rc4", 128, || {
        cipher.apply(black_box(&mut piece));
        black_box(&piece);
    });
}

#[tokio::test]
#[ignore = "local decoder throughput, run in release mode"]
async fn frame_costs() {
    let mut frame = Vec::new();
    PeerMessage::Piece {
        index: 3,
        begin: BLOCK_SIZE,
        block: vec![0x55; BLOCK_SIZE as usize].into(),
    }
    .write_to(&mut frame)
    .await
    .unwrap();
    let mut scratch = BytesMut::with_capacity(32 * 1024);
    let mib = 1024;
    let start = Instant::now();
    for _ in 0..mib * (1024 * 1024 / BLOCK_SIZE) {
        let mut reader = black_box(&frame[..]);
        let msg = PeerMessage::read_from_buf(&mut reader, &mut scratch)
            .await
            .unwrap();
        black_box(msg);
    }
    let elapsed = start.elapsed().as_secs_f64();
    eprintln!(
        "cost=piece_decode mib={mib} seconds={elapsed:.6} mib_s={:.2}",
        mib as f64 / elapsed
    );
}
