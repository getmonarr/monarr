//! A rescue deadline bounds the entire exchange. Ordinary PoS must still
//! receive a late response to record the existing pass/fail journal outcome.
use super::super::{
    read_transport_frame_bounded, transport_err, write_transport_frame_bounded, Result,
    TransportFrame,
};
use std::{
    io,
    pin::Pin,
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncWrite};

const EXPIRED: &str = "rescue proof phase deadline exceeded";

pub(in crate::peer_transport) struct Phase {
    started: Instant,
    budget: Option<Duration>,
    send_by: Option<Instant>,
}

impl Phase {
    pub(in crate::peer_transport) fn start(budget_ms: Option<u64>) -> Self {
        Self {
            started: Instant::now(),
            budget: budget_ms.map(Duration::from_millis),
            send_by: None,
        }
    }

    // A ready reply does not authorize revealing the challenge after the
    // original wake closes. Only the response can use the rest of the burst.
    pub(in crate::peer_transport) fn burst(&self, budget_ms: u64) -> Result<Self> {
        Ok(Self {
            started: Instant::now(),
            budget: self.budget.map(|_| Duration::from_millis(budget_ms)),
            send_by: self.deadline()?,
        })
    }

    fn measured_ms(&self, elapsed: Duration) -> Result<u64> {
        // Integer milliseconds are for the wire only. Truncation must never
        // turn a late proof into an on-time one.
        if self.budget.is_some_and(|budget| elapsed > budget) {
            return Err(transport_err(EXPIRED));
        }
        Ok(elapsed.as_millis() as u64)
    }

    fn deadline(&self) -> Result<Option<Instant>> {
        self.budget
            .map(|budget| {
                self.started
                    .checked_add(budget)
                    .ok_or_else(|| transport_err(EXPIRED))
            })
            .transpose()
    }

    pub(in crate::peer_transport) async fn before_challenge(
        &self,
        authorize: impl std::future::Future<Output = Result<()>>,
    ) -> Result<()> {
        let Some(deadline) = self.deadline()? else {
            return authorize.await;
        };
        tokio::time::timeout_at(deadline.into(), authorize)
            .await
            .map_err(|_| transport_err(EXPIRED))??;
        self.measured_ms(self.started.elapsed()).map(|_| ())
    }

    pub(in crate::peer_transport) async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        stream: &mut S,
        request: &TransportFrame,
        io_timeout: Duration,
        can_send: impl Fn() -> Result<()>,
    ) -> Result<(TransportFrame, u64)> {
        let reply = if let Some(deadline) = self.deadline()? {
            tokio::time::timeout_at(deadline.into(), async {
                let cutoff = self.send_by.map_or(deadline, |end| end.min(deadline));
                let mut writer = GuardedWriter {
                    inner: &mut *stream,
                    check: || {
                        can_send().map_err(|_| io::ErrorKind::PermissionDenied)?;
                        if Instant::now() >= cutoff {
                            return Err(io::Error::new(io::ErrorKind::TimedOut, EXPIRED));
                        }
                        Ok(())
                    },
                };
                tokio::time::timeout_at(
                    cutoff.into(),
                    write_transport_frame_bounded(&mut writer, request, io_timeout, None),
                )
                .await
                .map_err(|_| transport_err(EXPIRED))??;
                self.measured_ms(self.started.elapsed())?;
                read_transport_frame_bounded(stream, io_timeout, None).await
            })
            .await
            .map_err(|_| transport_err(EXPIRED))??
        } else {
            write_transport_frame_bounded(stream, request, io_timeout, None).await?;
            read_transport_frame_bounded(stream, io_timeout, None).await?
        };
        // A ready read, decryption or JSON parse can finish in a single poll
        // after the timer expired. Check again before accepting the frame.
        Ok((reply, self.measured_ms(self.started.elapsed())?))
    }
}

// Tokio may poll the inner future before checking the timer. In particular,
// a formerly blocked writer must not release challenge indices on a late poll.
pub(super) struct GuardedWriter<'a, S, F> {
    pub(super) inner: &'a mut S,
    pub(super) check: F,
}

impl<S: Unpin, F: Fn() -> io::Result<()>> GuardedWriter<'_, S, F> {
    fn current(&mut self) -> io::Result<Pin<&mut S>> {
        (self.check)()?;
        Ok(Pin::new(&mut *self.inner))
    }
}

impl<S: AsyncWrite + Unpin, F: Fn() -> io::Result<()> + Unpin> AsyncWrite
    for GuardedWriter<'_, S, F>
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.current()?.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.current()?.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.current()?.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer_transport::write_transport_frame;
    use tokio::io::{duplex, AsyncReadExt, BufWriter};

    fn wake() -> TransportFrame {
        TransportFrame::PosWake {
            challenge_id: "one".into(),
            info_hash_v1: "aa".repeat(20),
            witness_id: "bb".repeat(16),
        }
    }

    fn challenge() -> TransportFrame {
        TransportFrame::PosChallenge {
            challenge_id: "one".into(),
            info_hash_v1: "aa".repeat(20),
            witness_id: "bb".repeat(16),
            piece_indices: (0..8).collect(),
            nonce_hex: "cc".repeat(32),
            deadline_ms: 500,
        }
    }

    #[test]
    fn rescue_rejects_fractionally_late_proof_before_rounding() {
        let burst = Phase::start(Some(500));
        let limit = Duration::from_millis(500);
        assert_eq!(burst.measured_ms(limit).unwrap(), 500);
        assert!(burst.measured_ms(limit + Duration::from_nanos(1)).is_err());
    }

    #[tokio::test]
    async fn rescue_stalled_ready_and_silent_proof_use_original_deadline() {
        for request in [wake(), challenge()] {
            let (mut client, _peer) = duplex(4096);
            let mut phase = Phase::start(Some(500));
            phase.started -= Duration::from_millis(480);
            let err = phase
                .exchange(&mut client, &request, Duration::from_millis(200), || Ok(()))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(EXPIRED), "{err}");
        }
    }

    #[tokio::test]
    async fn rescue_blocked_write_and_buffer_flush_count_toward_deadline() {
        let io_timeout = Duration::from_secs(1);
        let (mut client, _peer) = duplex(1);
        let err = Phase::start(Some(20))
            .exchange(&mut client, &challenge(), io_timeout, || Ok(()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(EXPIRED), "{err}");
        let (client, _peer) = duplex(1);
        let mut buffered = BufWriter::with_capacity(4096, client);
        let err = Phase::start(Some(20))
            .exchange(&mut buffered, &challenge(), io_timeout, || Ok(()))
            .await
            .unwrap_err();
        assert!(err.to_string().contains(EXPIRED), "{err}");
    }

    #[tokio::test]
    async fn rescue_never_releases_late_challenge_even_on_ready_socket() {
        let mut expired = Phase::start(Some(500));
        expired.started -= Duration::from_millis(501);
        assert!(expired.before_challenge(async { Ok(()) }).await.is_err());
        let burst = expired.burst(500).unwrap();
        let (mut client, mut peer) = duplex(4096);
        assert!(burst
            .exchange(&mut client, &challenge(), Duration::from_secs(1), || Ok(()))
            .await
            .is_err());
        drop(client);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn blocked_challenge_does_not_resume_after_membership_withdrawal() {
        let (mut client, mut peer) = duplex(1);
        let allowed = std::cell::Cell::new(true);
        let authorize = || {
            if allowed.get() {
                Ok(())
            } else {
                Err(transport_err("withdrawn"))
            }
        };
        let phase = Phase::start(Some(1000));
        let challenge = challenge();
        let result = {
            let mut work = std::pin::pin!(phase.exchange(
                &mut client,
                &challenge,
                Duration::from_secs(2),
                authorize,
            ));
            tokio::select! {
                biased;
                _ = &mut work => panic!("a one-byte buffer cannot hold a challenge"),
                byte = peer.read_u8() => { byte.unwrap(); }
            }
            allowed.set(false);
            work.await
        };
        assert!(result.is_err());
        drop(client);
        assert_eq!(
            peer.read_u8().await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[tokio::test]
    async fn journaled_pos_still_returns_late_frame_for_strike_accounting() {
        let (mut client, mut peer) = duplex(4096);
        let ready = TransportFrame::PosReady {
            challenge_id: "one".into(),
            wake_ms: 4,
        };
        write_transport_frame(&mut peer, &ready).await.unwrap();
        let mut ordinary = Phase::start(None);
        ordinary.started -= Duration::from_secs(16);
        let (reply, ms) = ordinary
            .exchange(&mut client, &wake(), Duration::from_secs(1), || Ok(()))
            .await
            .unwrap();
        assert_eq!(reply, ready);
        assert!(ms >= 16_000);
    }
}
