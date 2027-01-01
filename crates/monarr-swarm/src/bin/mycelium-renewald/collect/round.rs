//! Daily key agreement requires every member of the same preapproved
//! panel. A majority of replies is insufficient, even on a retry.
use super::{reply_bytes, Bytes, Collector, JoinSet, Route, Uuid, Witness, Zeroizing, DEADLINE};
use crate::EPOCH_LIMIT;
use std::collections::BTreeSet;

impl Collector {
    fn panel(&self, ids: &[Uuid]) -> Option<Vec<&Witness>> {
        if self.1 != Route::Epoch
            || ids.len() != self.0.len()
            || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        {
            return None;
        }
        ids.iter()
            .map(|id| self.0.iter().find(|peer| peer.id == *id))
            .collect()
    }

    pub(crate) async fn round(&self, ids: &[Uuid], body: &[u8]) -> Option<Vec<Zeroizing<Vec<u8>>>> {
        if !(1..=EPOCH_LIMIT).contains(&body.len()) {
            return None;
        }
        // Check the entire panel before disclosing the body to anyone.
        let peers = self.panel(ids)?;
        let body = Bytes::from_owner(Zeroizing::new(body.to_vec()));
        tokio::time::timeout(DEADLINE, async {
            let mut jobs = JoinSet::new();
            let mut received = vec![None; peers.len()];
            for (index, peer) in peers.into_iter().enumerate() {
                let request = peer.request(body.clone());
                jobs.spawn(async move { (index, reply_bytes(request, EPOCH_LIMIT).await) });
            }
            while let Some(result) = jobs.join_next().await {
                let (index, response) = result.ok()?;
                received[index] = Some(response?);
            }
            received.into_iter().collect()
        })
        .await
        .ok()?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;

    #[test]
    fn epoch_round_requires_an_exact_panel_and_preserves_requested_order() {
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let endpoints: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
                json!({
                    "id": id, "url": format!("https://localhost:800{i}/epoch"),
                    "token": Uuid::new_v4().simple().to_string(),
                    "tls_root_der": STANDARD.encode(cert.cert.der()),
                })
            })
            .collect();
        let raw = serde_json::to_vec(&json!({"witnesses":endpoints})).unwrap();
        assert!(Collector::open(&raw).is_none());
        let client = Collector::open_epoch(&raw).unwrap();
        let order = [ids[2], ids[0], ids[1]];
        let panel = client.panel(&order).unwrap();
        assert!(panel.iter().map(|p| p.id).eq(order));
        assert!(client.panel(&ids[..2]).is_none());
        assert!(client.panel(&[ids[0], ids[1], ids[0]]).is_none());
        assert!(client.panel(&[ids[0], ids[1], Uuid::new_v4()]).is_none());
        let mut config = json!({"witnesses":&endpoints[..2]});
        assert!(Collector::open_epoch(&serde_json::to_vec(&config).unwrap()).is_none());
        config["witnesses"]
            .as_array_mut()
            .unwrap()
            .push(endpoints[2].clone());
        config["witnesses"][1]["url"] = json!("https://localhost:8001/approve");
        assert!(Collector::open_epoch(&serde_json::to_vec(&config).unwrap()).is_none());
    }
}
