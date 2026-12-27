//! One explicitly accepted file, one pinned TLS connection. No I/O goes
//! through the input queue. Neither a peer-provided IP nor a pathname exists
//! in this protocol. A cancelled read/write drops the connection, never resumes it.
use crate::{AuxPurpose, AuxiliarySecret, Stream, TransportError as Error};
use identity::{NodeIdentity, TrustPolicy};
use protocol::{
    frame::{decode_message, encode_message, Channel},
    wire::{file_frame::Body, FileBind, FileFrame, FileGrant},
    ALPN_FILES, FILE_CHUNK, MAX_FILE_BYTES,
};
use ring::hmac;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpSocket},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use zeroize::Zeroizing;

const OPEN: Duration = Duration::from_secs(10);
const IO: Duration = Duration::from_secs(10);
const LABEL: &[u8] = b"EXPORTER-bifrost-file-v1";
fn invalid() -> Error {
    Error::Protocol("invalid file transfer".into())
}
fn stalled(_: tokio::time::error::Elapsed) -> Error {
    Error::Io(std::io::ErrorKind::TimedOut.into())
}

/// The selected interface plus the authenticated peer's *actual* address.
pub struct Route {
    pub identity: Arc<NodeIdentity>,
    pub parent: AuxiliarySecret,
    pub local: IpAddr,
    pub peer: IpAddr,
    pub id: [u8; 16],
    pub size: u64,
}

impl Route {
    fn policy(&self) -> Result<TrustPolicy, Error> {
        if !self.parent.is_current()
            || self.local.is_unspecified()
            || self.peer.is_unspecified()
            || self.local.is_ipv4() != self.peer.is_ipv4()
            || self.size > MAX_FILE_BYTES
            || self.id == [0; 16]
        {
            return Err(invalid());
        }
        Ok(TrustPolicy::Pinned([self.parent.binding().peer].into()))
    }

    fn key(&self, grant: &FileGrant) -> Result<hmac::Key, Error> {
        if !protocol::files::valid_grant(grant) {
            return Err(invalid());
        }
        let mut nodes = [self.identity.node_id(), self.parent.binding().peer];
        nodes.sort_unstable();
        let mut context = [0; 96];
        context[..32].copy_from_slice(nodes[0].as_bytes());
        context[32..64].copy_from_slice(nodes[1].as_bytes());
        context[64..80].copy_from_slice(&self.id);
        context[80..].copy_from_slice(&grant.nonce);
        let key = self
            .parent
            .derive(AuxPurpose::FileBinding, &context)
            .map_err(|_| Error::LinkClosed)?;
        Ok(hmac::Key::new(hmac::HMAC_SHA256, key.expose_secret()))
    }

    /// Only call after a positive answer from the receiving user. This ephemeral
    /// port serves exactly the named peer; the listener dies with this grant.
    pub async fn listen(self) -> Result<Listener, Error> {
        let config = identity::server_config(&self.identity, self.policy()?, &[ALPN_FILES])?;
        let tcp = crate::manager::bind_listener(SocketAddr::new(self.local, 0)).await?;
        let grant = FileGrant {
            port: u32::from(tcp.local_addr()?.port()),
            nonce: identity::random16()?.to_vec(),
        };
        let key = self.key(&grant)?;
        Ok(Listener {
            route: self,
            tcp,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            key,
            grant,
        })
    }

    pub async fn connect(self, grant: FileGrant) -> Result<Sender, Error> {
        timeout(OPEN, async move {
            let config = identity::client_config(&self.identity, self.policy()?, &[ALPN_FILES])?;
            let key = self.key(&grant)?;
            let tcp = if self.local.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            tcp.bind(SocketAddr::new(self.local, 0))?;
            let tcp = tcp
                .connect(SocketAddr::new(self.peer, grant.port as u16))
                .await?;
            let tls = TlsConnector::from(Arc::new(config))
                .connect(identity::server_name(self.peer), tcp)
                .await?;
            let conn = tls.get_ref().1;
            if conn.alpn_protocol() != Some(ALPN_FILES.as_bytes()) {
                return Err(invalid());
            }
            let mut proof = Zeroizing::new([0; 32]);
            conn.export_keying_material(&mut *proof, LABEL, Some(&[]))?;
            let bind = FileBind {
                parent_id: self.parent.binding().connection_id.to_vec(),
                offer_id: self.id.to_vec(),
                proof: hmac::sign(&key, &*proof).as_ref().to_vec(),
            };
            let mut stream = Stream::Client(Box::new(tls));
            write(&mut stream, 1, Body::Bind(bind)).await?;
            if !matches!(read(&mut stream, 1).await?, Body::Ready(true))
                || !self.parent.is_current()
            {
                return Err(invalid());
            }
            Ok(Sender {
                stream,
                parent: self.parent,
                remaining: self.size,
                seq: 2,
            })
        })
        .await
        .map_err(stalled)?
    }
}

pub struct Listener {
    route: Route,
    tcp: TcpListener,
    acceptor: TlsAcceptor,
    key: hmac::Key,
    grant: FileGrant,
}
impl Listener {
    pub fn grant(&self) -> &FileGrant {
        &self.grant
    }
    pub async fn accept(self) -> Result<Receiver, Error> {
        timeout(OPEN, async move {
            let (socket, remote) = self.tcp.accept().await?;
            drop(self.tcp);
            if remote.ip() != self.route.peer || !self.route.parent.is_current() {
                return Err(invalid());
            }
            let mut tls = self.acceptor.accept(socket).await?;
            let conn = tls.get_ref().1;
            if conn.alpn_protocol() != Some(ALPN_FILES.as_bytes()) {
                return Err(invalid());
            }
            let mut proof = Zeroizing::new([0; 32]);
            conn.export_keying_material(&mut *proof, LABEL, Some(&[]))?;
            let Body::Bind(bind) = read(&mut tls, 1).await? else {
                return Err(invalid());
            };
            if bind.parent_id != self.route.parent.binding().connection_id
                || bind.offer_id != self.route.id
                || hmac::verify(&self.key, &*proof, &bind.proof).is_err()
                || !self.route.parent.is_current()
            {
                return Err(invalid());
            }
            let mut stream = Stream::Server(Box::new(tls));
            write(&mut stream, 1, Body::Ready(true)).await?;
            Ok(Receiver {
                stream,
                parent: self.route.parent,
                remaining: self.route.size,
                seq: 2,
                ended: false,
            })
        })
        .await
        .map_err(stalled)?
    }
}

pub struct Sender {
    stream: Stream,
    parent: AuxiliarySecret,
    remaining: u64,
    seq: u64,
}
impl Sender {
    /// Return the caller's chunk buffer for reuse. On interruption the consuming
    /// operation also drops the TLS stream, including any partially written frame.
    pub async fn chunk(mut self, bytes: Vec<u8>) -> Result<(Self, Vec<u8>), Error> {
        let n = bytes.len();
        if !self.parent.is_current() || n == 0 || n as u64 != self.remaining.min(FILE_CHUNK as u64)
        {
            return Err(invalid());
        }
        let Body::Data(bytes) = write(&mut self.stream, self.seq, Body::Data(bytes)).await? else {
            unreachable!()
        };
        self.remaining -= n as u64;
        self.seq += 1;
        Ok((self, bytes))
    }

    /// No more data. Until Saved arrives, the sender cannot claim publication.
    pub async fn finish(mut self) -> Result<Receipt, Error> {
        if self.remaining != 0 || !self.parent.is_current() {
            return Err(invalid());
        }
        write(&mut self.stream, self.seq, Body::End(true)).await?;
        Ok(Receipt(self.stream))
    }
}

pub struct Receipt(Stream);
impl Receipt {
    pub async fn saved(mut self) -> Result<(), Error> {
        if !matches!(read(&mut self.0, 2).await?, Body::Saved(true)) {
            return Err(invalid());
        }
        Ok(())
    }
}

pub struct Receiver {
    stream: Stream,
    parent: AuxiliarySecret,
    remaining: u64,
    seq: u64,
    ended: bool,
}
impl Receiver {
    pub fn still_authorized(&self) -> bool {
        self.parent.is_current()
    }
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
        if self.ended || !self.still_authorized() || self.seq == 0 {
            return Err(invalid());
        }
        let seq = std::mem::take(&mut self.seq);
        match read(&mut self.stream, seq).await? {
            Body::Data(chunk)
                if !chunk.is_empty()
                    && chunk.len() as u64 == self.remaining.min(FILE_CHUNK as u64) =>
            {
                self.remaining -= chunk.len() as u64;
                self.seq = seq + 1;
                Ok(Some(chunk))
            }
            Body::End(true) if self.remaining == 0 => {
                self.ended = true;
                Ok(None)
            }
            _ => Err(invalid()),
        }
    }
    /// Called only *after* verified publication. A lost receipt cannot roll back a file.
    pub async fn saved(mut self) -> Result<(), Error> {
        if !self.ended {
            return Err(invalid());
        }
        write(&mut self.stream, 2, Body::Saved(true)).await?;
        Ok(())
    }
}

async fn write<W: AsyncWrite + Unpin>(out: &mut W, seq: u64, body: Body) -> Result<Body, Error> {
    let envelope = FileFrame {
        seq,
        body: Some(body),
    };
    let bytes = encode_message(Channel::Files, &envelope).map_err(|_| invalid())?;
    timeout(IO, async {
        out.write_all(&bytes).await?;
        out.flush().await
    })
    .await
    .map_err(stalled)??;
    Ok(envelope.body.unwrap())
}

async fn read<R: AsyncRead + Unpin>(input: &mut R, seq: u64) -> Result<Body, Error> {
    timeout(IO, async {
        let len = input.read_u32().await? as usize;
        if !(1..=protocol::MAX_FRAME_FILES).contains(&len) {
            return Err(invalid());
        }
        let mut bytes = vec![0; 4 + len];
        bytes[..4].copy_from_slice(&(len as u32).to_be_bytes());
        input.read_exact(&mut bytes[4..]).await?;
        let message: FileFrame = decode_message(Channel::Files, &bytes)
            .map_err(|_| invalid())?
            .ok_or_else(invalid)?;
        if message.seq != seq {
            return Err(invalid());
        }
        message.body.ok_or_else(invalid)
    })
    .await
    .map_err(stalled)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auxiliary::AuxiliaryState, AuxiliaryBinding};

    fn routes(size: u64) -> ([Arc<AuxiliaryState>; 2], Route, Route) {
        let a = Arc::new(NodeIdentity::generate().unwrap());
        let b = Arc::new(NodeIdentity::generate().unwrap());
        let state = [
            Arc::new(AuxiliaryState::new()),
            Arc::new(AuxiliaryState::new()),
        ];
        let addr = IpAddr::from([127, 0, 0, 1]);
        let route = |i: usize, identity: Arc<NodeIdentity>, remote: &NodeIdentity| {
            state[i].establish(
                Box::new(Zeroizing::new([2; 32])),
                AuxiliaryBinding {
                    peer: remote.node_id(),
                    connection_id: [1; 16],
                    generation: [i as u8; 16],
                },
            );
            Route {
                identity,
                parent: state[i].handle().unwrap(),
                local: addr,
                peer: addr,
                id: [3; 16],
                size,
            }
        };
        let left = route(0, a.clone(), &b);
        let right = route(1, b, &a);
        (state, left, right)
    }

    #[tokio::test]
    async fn files_mtls_accepts_empty_and_multichunk_only_after_an_explicit_saved_receipt() {
        for size in [0, 1, FILE_CHUNK, FILE_CHUNK * 2 + 37] {
            let (_parents, left, right) = routes(size as u64);
            let listener = right.listen().await.unwrap();
            let grant = listener.grant().clone();
            let payload = vec![7u8; size];
            let ((), received) = tokio::join!(
                async {
                    let mut sender = left.connect(grant).await.unwrap();
                    for data in payload.chunks(FILE_CHUNK) {
                        (sender, _) = sender.chunk(data.to_vec()).await.unwrap();
                    }
                    sender.finish().await.unwrap().saved().await.unwrap();
                },
                async {
                    let mut receiver = listener.accept().await.unwrap();
                    let mut bytes = Vec::new();
                    while let Some(data) = receiver.chunk().await.unwrap() {
                        bytes.extend_from_slice(&data);
                    }
                    receiver.saved().await.unwrap();
                    bytes
                }
            );
            assert_eq!(received, payload);
        }
    }

    #[tokio::test]
    async fn files_reject_a_wrong_peer_offer_nonce_or_parent_before_any_data() {
        for fault in 0..4 {
            let (_parents, mut left, right) = routes(5);
            let listener = right.listen().await.unwrap();
            let mut grant = listener.grant().clone();
            let replaced = Arc::new(AuxiliaryState::new());
            match fault {
                0 => left.identity = Arc::new(NodeIdentity::generate().unwrap()),
                1 => left.id[5] ^= 1,
                2 => grant.nonce[0] ^= 1,
                _ => {
                    replaced.establish(Box::new(Zeroizing::new([7; 32])), left.parent.binding());
                    left.parent = replaced.handle().unwrap();
                }
            }
            let (a, b) = tokio::join!(left.connect(grant), listener.accept());
            assert!(a.is_err() && b.is_err(), "fault {fault}");
        }
    }

    #[tokio::test]
    async fn files_refuse_early_completion_and_drop_data_on_revocation() {
        for case in 0..4 {
            let (parents, left, right) = routes(12);
            let listener = right.listen().await.unwrap();
            let grant = listener.grant().clone();
            let (a, b) = tokio::join!(left.connect(grant), listener.accept());
            let (mut out, mut input) = (a.unwrap(), b.unwrap());
            match case {
                0 => assert!(out.finish().await.is_err()),
                1 => {
                    parents[0].invalidate();
                    assert!(out.chunk(vec![1; 12]).await.is_err());
                }
                2 => {
                    write(&mut out.stream, 2, Body::End(true)).await.unwrap();
                    assert!(input.chunk().await.is_err());
                }
                _ => {
                    write(&mut out.stream, 2, Body::Data(vec![1; 13]))
                        .await
                        .unwrap();
                    assert!(input.chunk().await.is_err());
                }
            }
            assert!(input.saved().await.is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn files_reject_unbounded_lengths_skipped_sequence_and_stalled_writes() {
        for len in [0u32, 65_537, u32::MAX] {
            let bytes = len.to_be_bytes();
            assert!(matches!(
                read(&mut bytes.as_slice(), 1).await,
                Err(Error::Protocol(_))
            ));
        }
        let bytes = encode_message(
            Channel::Files,
            &FileFrame {
                seq: 2,
                body: Some(Body::Ready(true)),
            },
        )
        .unwrap();
        assert!(read(&mut bytes.as_slice(), 1).await.is_err());
        let (mut io, _peer) = tokio::io::duplex(4);
        assert!(
            matches!(write(&mut io,1,Body::Data(vec![1;100])).await,Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::TimedOut)
        );
        assert!(
            matches!(read(&mut io,1).await,Err(Error::Io(e)) if e.kind()==std::io::ErrorKind::TimedOut)
        );
    }
}
