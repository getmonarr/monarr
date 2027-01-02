//! Separate opt-in Unix HTTP listeners. Each connection accepts a signed
//! Hello and one matching command. Neither dispatches administrator requests.
mod follow;
mod grants;
mod page;
#[cfg(test)]
mod tests;

use super::Daemon;
use grants::{active, signed, verifies};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use mycelium_api::{
    nonce, now, Call, Error, Grant, Hello, Message, Query, Readiness, Receipt, Request, Response,
    Result, Scope, Service, Signed, Storage, View, Welcome, MAX_REPLY, MAX_REQUEST, PATH,
    SESSION_SECONDS,
};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::time::timeout;

pub(super) struct Readers {
    generation: String,
    pending: Mutex<grants::Pending>,
    follows: Option<follow::Follows>,
}

struct Session {
    grant: Grant,
    required: Scope,
    welcome: Welcome,
}

impl Daemon {
    fn hello(&self, hello: Signed<Hello>) -> Result<(Session, Signed<Welcome>)> {
        let readers = self.readers.as_ref().ok_or(Error::ReaderDenied)?;
        let db = self.journal().map_err(|_| Error::OwnerUnavailable)?;
        let grant = active(&db, &hello.body.grant_id).map_err(|_| Error::ReaderDenied)?;
        if !verifies(&grant.client, &hello.body.bytes(), &hello.signature) {
            return Err(Error::ReaderDenied);
        }
        let version = hello.body.negotiate(&grant)?;
        let storage_protocol = grant
            .pool
            .as_ref()
            .map(|_| monarr_storage::payload::PROTOCOL);
        if storage_protocol != hello.body.required_storage_protocol {
            return Err(Error::IncompatibleReader);
        }
        let welcome = Welcome {
            service: Service::Myceliumd,
            version,
            scopes: grant.scopes(),
            reader_policy: mycelium_api::READER_POLICY,
            storage_protocol,
            hello_digest: hello.body.fingerprint(),
            grant_digest: grant.fingerprint(),
            generation: readers.generation.clone(),
            nonce: nonce(),
            expires_at: now()?.saturating_add(SESSION_SECONDS),
        };
        let reply = signed(&db, welcome.clone());
        Ok((
            Session {
                grant,
                required: hello.body.required,
                welcome,
            },
            reply,
        ))
    }

    async fn reader_storage(&self, grant: &Grant) -> Result<Storage> {
        let (client, pool) = match (&self.storage, grant.pool.as_deref()) {
            (None, None) => return Ok(Storage::NotConfigured {}),
            (Some(client), Some(pool)) => (client, pool),
            _ => return Err(Error::StoragePoolChanged),
        };
        // A disconnected broker does not erase a local catalog. Positive
        // evidence of another pool invalidates the audience for both reads.
        match timeout(Duration::from_secs(2), client.probe_health(pool)).await {
            Ok(Ok(health)) => Ok(Storage::Online {
                protocol: health.protocol,
                writes_allowed: health.allow_writes,
            }),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Err(Error::StoragePoolChanged)
            }
            Err(_) | Ok(Err(_)) => Ok(Storage::Offline {}),
        }
    }

    async fn readiness(&self, storage: Storage) -> Readiness {
        let catalog = match self.swarm.catalog_status().await {
            Ok((true, seq, last)) => Some(page::freshness(seq, last)),
            _ => None,
        };
        let transport_live = self
            .swarm
            .backend_if_open()
            .await
            .is_some_and(|b| b.has_live_transport());
        let membership_active = self.auth.membership_active();
        Readiness {
            catalog,
            membership_active,
            mailbox_configured: membership_active.is_some(),
            mailbox_reachable: None,
            transport_live,
            storage,
            payload_reads_verified: None,
            settlement_ready: None,
        }
    }

    fn authorize(
        &self,
        session: &Session,
    ) -> Result<std::sync::MutexGuard<'_, crate::journal::Journal>> {
        let readers = self.readers.as_ref().ok_or(Error::ReaderDenied)?;
        let db = self.journal().map_err(|_| Error::OwnerUnavailable)?;
        let current = now()?;
        if session.welcome.generation != readers.generation
            || session.welcome.expires_at <= current
            || session.welcome.expires_at > current.saturating_add(SESSION_SECONDS)
        {
            return Err(Error::StaleSession);
        }
        if active(&db, &session.grant.id).as_ref() != Ok(&session.grant) {
            return Err(Error::ReaderDenied);
        }
        if let Some(pool) = &session.grant.pool {
            db.check_pool(pool).map_err(|_| Error::StoragePoolChanged)?;
        }
        Ok(db)
    }

    async fn read_once(&self, session: Session, call: Signed<Call>) -> Result<Signed<Receipt>> {
        if call.body.session != session.welcome.fingerprint() {
            return Err(Error::StaleSession);
        }
        if !verifies(&session.grant.client, &call.body.bytes(), &call.signature) {
            return Err(Error::ReaderDenied);
        }
        let query = &call.body.query;
        query.validate()?;
        if session.required != query.scope() || !session.grant.scopes().contains(&query.scope()) {
            return Err(Error::ScopeRequired);
        }
        drop(self.authorize(&session)?);
        let storage = self.reader_storage(&session.grant).await?;
        let view = match query {
            Query::GetReadiness {} => View::Readiness(self.readiness(storage).await),
            Query::ListReleases {
                query,
                limit,
                after,
            } => View::Releases(
                self.releases(&session.grant, query, *limit, after.as_deref())
                    .await?,
            ),
        };
        view.validate(query, &session.welcome)?;
        // Revocation and signing are serialized in the same owner journal.
        // Never retain that lock across a broker or catalog await.
        let db = self.authorize(&session)?;
        Ok(signed(
            &db,
            Receipt {
                call_digest: call.body.fingerprint(),
                view,
            },
        ))
    }
}

enum Phase {
    New,
    Ready(Box<Session>),
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Route {
    Reader,
    Follows,
}

impl Route {
    fn path(self) -> &'static str {
        match self {
            Self::Reader => PATH,
            Self::Follows => mycelium_api::follow::PATH,
        }
    }

    async fn dispatch(
        self,
        owner: &Arc<Daemon>,
        state: &Mutex<Phase>,
        request: Request,
    ) -> Result<Response> {
        let phase = {
            let mut guard = state.lock().map_err(|_| Error::OwnerUnavailable)?;
            std::mem::replace(&mut *guard, Phase::Closed)
        };
        match (phase, request) {
            (Phase::New, Request::Hello(hello)) => {
                if (self == Self::Follows) != (hello.body.required == Scope::Follows) {
                    return Err(Error::ScopeRequired);
                }
                if self == Self::Follows
                    && owner.readers.as_ref().is_none_or(|r| r.follows.is_none())
                {
                    return Err(Error::FollowDisabled);
                }
                let (session, reply) = owner.hello(hello)?;
                *state.lock().map_err(|_| Error::OwnerUnavailable)? =
                    Phase::Ready(Box::new(session));
                Ok(Response::Welcome(reply))
            }
            (Phase::Ready(session), Request::Read(call)) if self == Self::Reader => {
                owner.read_once(*session, call).await.map(Response::View)
            }
            (Phase::Ready(session), Request::Follow(call)) if self == Self::Follows => {
                let reply = owner.follow_once(*session, *call).await?;
                Ok(Response::Follow(Box::new(reply)))
            }
            _ => Err(Error::StaleSession),
        }
    }

    async fn decode(self, req: hyper::Request<Incoming>) -> Result<Request> {
        let h = req.headers();
        if req.method() != hyper::Method::POST
            || req.uri() != self.path()
            || req.version() != hyper::Version::HTTP_11
            || h.get("host").is_none_or(|v| v != "mycelium.local")
            || h.get("content-type")
                .is_none_or(|v| v != "application/json")
            || h.contains_key("origin")
            || h.contains_key("transfer-encoding")
            || h.get("content-length")
                .and_then(|v| v.to_str().ok()?.parse::<usize>().ok())
                .is_none_or(|len| len == 0 || len > MAX_REQUEST)
        {
            return Err(Error::InvalidRequest);
        }
        let bytes = Limited::new(req.into_body(), MAX_REQUEST)
            .collect()
            .await
            .map_err(|_| Error::InvalidRequest)?
            .to_bytes();
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidRequest)
    }

    pub(crate) async fn serve(self, owner: Arc<Daemon>, stream: UnixStream) {
        let state = Mutex::new(Phase::New);
        let service = service_fn(|req| async {
            let response = match self.decode(req).await {
                Ok(request) => self.dispatch(&owner, &state, request).await,
                Err(error) => Err(error),
            }
            .unwrap_or_else(Response::Error);
            let mut builder = hyper::Response::builder()
                .header("content-type", "application/json")
                .header("cache-control", "no-store");
            if !matches!(response, Response::Welcome(_)) {
                builder = builder.header("connection", "close");
            }
            let bytes = serde_json::to_vec(&response)
                .ok()
                .filter(|b| b.len() <= MAX_REPLY)
                .unwrap_or_else(|| br#"{"error":"owner_unavailable"}"#.to_vec());
            Ok::<_, Infallible>(
                builder
                    .body(Full::new(Bytes::from(bytes)))
                    .expect("fixed response headers"),
            )
        });
        let connection = http1::Builder::new()
            .max_buf_size(16 * 1024)
            .max_headers(16)
            .serve_connection(TokioIo::new(stream), service);
        let _ = timeout(Duration::from_secs(SESSION_SECONDS), connection).await;
    }
}
