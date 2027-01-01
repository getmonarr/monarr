//! Disposable loopback proof fixture. Reads a small synthetic sample once.
//! Only private torrent metadata is written. No credential or payload logging.
use clap::Parser;
use monarr_bt::{
    bencode::BencodeValue::{Bytes, Dict, Int},
    mycelium::sha1_bytes,
    wire::{Handshake, PeerMessage, BLOCK_SIZE},
};
use percent_encoding::percent_decode_str;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

#[derive(Parser)]
#[command(
    about = "Synthetic loopback HTTP trackers and TCP verification peers. Never use live media."
)]
struct Args {
    /// Existing small synthetic file in an enrolled payload pool.
    sample: PathBuf,
    /// Separate private directory for A.torrent and B.torrent.
    metadata: PathBuf,
    /// Keep the first peer connection open for broker-down and recovery reads.
    #[arg(long)]
    outage_check: bool,
}

fn emit(value: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()
}

const INTERVAL: Duration = Duration::from_secs(60);

struct Session {
    id: [u8; 20],
    key: [u8; 8],
    port: u16,
    last_announce: Instant,
    verified: u64,
}

struct Fixture {
    name: &'static str,
    tracker: TcpListener,
    peer: TcpListener,
    origin: String,
    info: [u8; 20],
    session: Option<Session>,
    proofs: Vec<[u8; 32]>,
    markers: Option<PathBuf>,
    starts: usize,
    length: u32,
}

fn invalid() -> io::Error {
    io::Error::other("fixture did not match")
}

impl Fixture {
    async fn new(
        name: &'static str,
        info: [u8; 20],
        proofs: &[[u8; 32]],
        markers: Option<&PathBuf>,
        length: u32,
    ) -> io::Result<Self> {
        let tracker = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", tracker.local_addr()?);
        Ok(Self {
            name,
            tracker,
            origin,
            info,
            session: None,
            proofs: proofs.to_owned(),
            markers: markers.cloned(),
            starts: 0,
            length,
            peer: TcpListener::bind("127.0.0.1:0").await?,
        })
    }

    async fn announce(&mut self, stream: TcpStream) -> io::Result<()> {
        let observed = Instant::now();
        let mut reader = BufReader::new(stream.take(8192));
        let mut line = String::new();
        reader.read_line(&mut line).await?;
        let query = line
            .strip_prefix("GET /announce?")
            .and_then(|s| s.split_ascii_whitespace().next())
            .ok_or_else(invalid)?;
        let mut fields = BTreeMap::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').ok_or_else(invalid)?;
            if fields
                .insert(key, percent_decode_str(value).collect::<Vec<_>>())
                .is_some()
            {
                return Err(invalid());
            }
        }
        let mut header = String::new();
        loop {
            header.clear();
            if reader.read_line(&mut header).await? == 0 {
                return Err(invalid());
            }
            if header == "\r\n" {
                break;
            }
        }
        let field = |key: &str| fields.get(key).map(Vec::as_slice).unwrap_or_default();
        if field("info_hash") != self.info || field("left") != b"0" || field("downloaded") != b"0" {
            return Err(invalid());
        }
        let id: [u8; 20] = field("peer_id").try_into().map_err(|_| invalid())?;
        let key: [u8; 8] = field("key").try_into().map_err(|_| invalid())?;
        let number = |name| {
            std::str::from_utf8(field(name))
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .ok_or_else(invalid)
        };
        let port = u16::try_from(number("port")?).map_err(|_| invalid())?;
        let uploaded = number("uploaded")?;
        if port < 1024 || !key.iter().all(u8::is_ascii_hexdigit) {
            return Err(invalid());
        }
        let (event, elapsed_ms) = match field("event") {
            b"started" => {
                if uploaded != 0 || self.session.as_ref().is_some_and(|s| s.id == id) {
                    return Err(invalid());
                }
                self.starts += 1;
                self.session = Some(Session {
                    id,
                    key,
                    port,
                    last_announce: observed,
                    verified: 0,
                });
                ("started", 0)
            }
            b"stopped" | b"" => {
                let session = self.session.as_mut().ok_or_else(invalid)?;
                if (session.id, session.key, session.port) != (id, key, port)
                    || uploaded != session.verified
                {
                    return Err(invalid());
                }
                let elapsed = observed.duration_since(session.last_announce);
                if field("event") == b"stopped" {
                    self.session = None;
                    ("stopped", elapsed.as_millis())
                } else {
                    if elapsed < INTERVAL {
                        return Err(invalid());
                    }
                    session.last_announce = observed;
                    ("periodic", elapsed.as_millis())
                }
            }
            _ => return Err(invalid()),
        };
        // One measured peer per session. A refresh verifies the reported
        // count without provoking a second request for the same piece.
        let mut peers = Vec::new();
        if event == "started" {
            peers.extend([127, 0, 0, 1]);
            peers.extend(self.peer.local_addr()?.port().to_be_bytes());
        }
        let reply = Dict(BTreeMap::from([
            (b"interval".to_vec(), Int(INTERVAL.as_secs() as i64)),
            (b"peers".to_vec(), Bytes(peers)),
        ]))
        .encode();
        let mut stream = reader.into_inner().into_inner();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    reply.len()
                )
                .as_bytes(),
            )
            .await?;
        stream.write_all(&reply).await?;
        emit(json!({"job":self.name,"event":event,"session":self.starts,
            "uploaded":uploaded,"left":0,"downloaded":0,"elapsed_ms":elapsed_ms,
            "interval_secs":INTERVAL.as_secs()}))
    }

    async fn verify(&mut self, mut stream: TcpStream) -> io::Result<()> {
        let handshake = Handshake::read_from(&mut stream)
            .await
            .map_err(|_| invalid())?;
        if handshake.info_hash != self.info
            || Some(handshake.peer_id) != self.session.as_ref().map(|s| s.id)
            || handshake.reserved != [0; 8]
        {
            return Err(invalid());
        }
        let reply = Handshake::new(self.info, [self.name.as_bytes()[0]; 20], false);
        stream.write_all(&reply.encode()).await?;
        if !matches!(PeerMessage::read_from(&mut stream).await,Ok(PeerMessage::Bitfield(map)) if map.first().is_some_and(|b|b&0x80!=0))
        {
            return Err(invalid());
        }
        PeerMessage::Interested
            .write_to(&mut stream)
            .await
            .map_err(|_| invalid())?;
        if !matches!(
            PeerMessage::read_from(&mut stream).await,
            Ok(PeerMessage::Unchoke)
        ) {
            return Err(invalid());
        }
        self.request(&mut stream, 0, "verified").await?;
        if let Some(dir) = self.markers.clone().filter(|_| self.starts == 1) {
            for (index, phase) in [(1, "broker_down"), (2, "broker_recovered")] {
                let path = dir.join(phase);
                while !path.try_exists()? {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                self.request(&mut stream, index, phase).await?;
            }
        }
        Ok(())
    }

    async fn request(&mut self, stream: &mut TcpStream, index: u32, phase: &str) -> io::Result<()> {
        PeerMessage::Request {
            index,
            begin: 0,
            length: self.length,
        }
        .write_to(stream)
        .await
        .map_err(|_| invalid())?;
        let Ok(PeerMessage::Piece {
            index: actual,
            begin: 0,
            block,
        }) = PeerMessage::read_from(stream).await
        else {
            return Err(invalid());
        };
        let digest: [u8; 32] = Sha256::digest(&block).into();
        if actual != index
            || block.len() != self.length as usize
            || self.proofs.get(index as usize) != Some(&digest)
        {
            return Err(invalid());
        }
        self.session.as_mut().ok_or_else(invalid)?.verified += block.len() as u64;
        emit(json!({"job":self.name,"event":phase,"session":self.starts,
            "piece":index,"bytes":block.len(),"sha256":hex::encode(digest)}))
    }

    async fn run(mut self) -> io::Result<()> {
        let deadline = Duration::from_secs(if self.markers.is_some() { 30 } else { 8 });
        loop {
            let result = tokio::select! {
                stream=self.tracker.accept()=>timeout(deadline,self.announce(stream?.0)).await,
                stream=self.peer.accept()=>timeout(deadline,self.verify(stream?.0)).await,
            };
            if !matches!(result, Ok(Ok(()))) {
                emit(json!({"job":self.name,"event":"rejected"}))?;
            }
        }
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let args = Args::parse();
    monarr_storage::payload::guard_legacy_path(&args.metadata)?;
    if !fs::symlink_metadata(&args.metadata)?.is_dir()
        || !fs::symlink_metadata(&args.sample)?.is_file()
    {
        return Err(invalid());
    }
    let mut sample = OpenOptions::new().read(true).open(&args.sample)?;
    let size = sample.metadata()?.len();
    if !(1..=16 * 1024 * 1024).contains(&size) {
        return Err(invalid());
    }
    let length = size.min(BLOCK_SIZE as u64) as u32;
    let mut data = vec![0; BLOCK_SIZE as usize];
    let mut hashes = Vec::new();
    let mut proofs = Vec::new();
    let markers = args.outage_check.then_some(&args.metadata);
    if args.outage_check
        && (size < 3 * BLOCK_SIZE as u64
            || args.metadata.join("broker_down").try_exists()?
            || args.metadata.join("broker_recovered").try_exists()?)
    {
        return Err(invalid());
    }
    let mut left = size;
    while left > 0 {
        let n = left.min(BLOCK_SIZE as u64) as usize;
        sample.read_exact(&mut data[..n])?;
        if proofs.len() < 3 {
            proofs.push(Sha256::digest(&data[..n]).into());
        }
        hashes.extend(sha1_bytes(&data[..n]));
        left -= n as u64;
    }
    drop(sample);
    drop(data);
    let info = Dict(BTreeMap::from([
        (b"name".to_vec(), Bytes(b"sample".to_vec())),
        (b"length".to_vec(), Int(size as i64)),
        (b"piece length".to_vec(), Int(i64::from(BLOCK_SIZE))),
        (b"pieces".to_vec(), Bytes(hashes)),
        (b"private".to_vec(), Int(1)),
    ]));
    let hash = sha1_bytes(&info.encode());
    let a = Fixture::new("A", hash, &proofs, markers, length).await?;
    let b = Fixture::new("B", hash, &proofs, markers, length).await?;
    for fixture in [&a, &b] {
        let raw = Dict(BTreeMap::from([
            (
                b"announce".to_vec(),
                Bytes(format!("{}/announce", fixture.origin).into_bytes()),
            ),
            (b"info".to_vec(), info.clone()),
        ]))
        .encode();
        let mut output = OpenOptions::new();
        output.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            output.mode(0o600);
        }
        output
            .open(args.metadata.join(format!("{}.torrent", fixture.name)))?
            .write_all(&raw)?;
    }
    emit(json!({"a":a.origin,"b":b.origin}))?;
    tokio::select! { result=a.run()=>result,result=b.run()=>result,result=tokio::signal::ctrl_c()=>result }
}
