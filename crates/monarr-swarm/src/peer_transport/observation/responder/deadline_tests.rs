use super::*;
use std::pin::Pin;
use std::task::{Context, Poll};

fn job(retired: &CancellationToken) -> Deadline<'_> {
    Deadline {
        at: Instant::now() + Duration::from_secs(30),
        expires: Utc::now() + chrono::Duration::seconds(30),
        retired,
    }
}

#[test]
fn submillisecond_overruns_and_shorter_job_lifetimes_are_rejected() {
    let token = CancellationToken::new();
    let job = job(&token);
    let received = Instant::now();
    for budget in [POS_WAKE_BUDGET_MS, 1200] {
        let phase = job.phase(received, budget);
        let end = received + Duration::from_millis(budget);
        let tick = Duration::from_micros(250);
        assert!(phase.check_at(end - tick).is_ok());
        assert!(phase.check_at(end + tick).is_err());
    }
    let short = job.phase(received, 10);
    assert_eq!(short.phase(received, 1200).at, short.at);
    assert!(Deadline {
        expires: Utc::now(),
        ..job
    }
    .check()
    .is_err());
}

#[tokio::test]
async fn stalled_work_times_out_and_expired_work_is_never_polled() {
    let token = CancellationToken::new();
    let limit = job(&token).phase(Instant::now(), 20);
    let blocked = std::future::pending::<Result<()>>();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), limit.run(blocked))
            .await
            .expect("stalled authorization outlived its deadline")
            .is_err()
    );
    let mut ran = false;
    assert!(limit
        .run(async {
            ran = true;
            Ok(())
        })
        .await
        .is_err());
    assert!(!ran);
}

// Model a blocked Noise write or a buffered reply whose flush cannot drain.
#[derive(Default)]
struct Blocked {
    block_write: bool,
    wrote: bool,
    flushed: bool,
}

impl AsyncWrite for Blocked {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.wrote = true;
        if self.block_write {
            Poll::Pending
        } else {
            Poll::Ready(Ok(bytes.len()))
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.flushed = true;
        Poll::Pending
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        panic!("responder must discard a stalled stream")
    }
}

#[tokio::test]
async fn phase_deadline_covers_write_and_flush_even_with_longer_frame_timeout() {
    let token = CancellationToken::new();
    let frame = TransportFrame::PosReady {
        challenge_id: Uuid::new_v4().to_string(),
        wake_ms: 0,
    };
    for block_write in [true, false] {
        let mut writer = Blocked {
            block_write,
            ..Default::default()
        };
        let deadline = job(&token).phase(Instant::now(), 50);
        let send = deadline.run(async {
            write_transport_frame_bounded(
                &mut GuardedWriter {
                    inner: &mut writer,
                    check: || deadline.check(),
                },
                &frame,
                Duration::from_secs(10),
                Some(&token),
            )
            .await
        });
        assert!(tokio::time::timeout(Duration::from_secs(2), send)
            .await
            .expect("frame timeout replaced phase deadline")
            .is_err());
        assert!(writer.wrote);
        assert_eq!(writer.flushed, !block_write);
    }
}

#[tokio::test]
async fn withdrawal_during_synchronous_work_prevents_release_and_success() {
    let token = CancellationToken::new();
    let deadline = job(&token);
    let mut bytes = vec![];
    let mut writer = GuardedWriter {
        inner: &mut bytes,
        check: || deadline.check(),
    };
    let result = deadline
        .run(async {
            token.cancel();
            assert!(writer.write_all(b"late").await.is_err());
            assert!(writer.flush().await.is_err());
            Ok(())
        })
        .await;
    assert!(result.is_err() && bytes.is_empty());
}
