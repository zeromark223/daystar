use super::*;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{CloseCode, Data, OpCode};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

type Client = tokio_tungstenite::WebSocketStream<TcpStream>;

/// A connection served by `connection` (plain TCP, or as if over TLS), and a
/// client on the other end.
struct Pair {
    client: Client,
    peer: Arc<dyn Peer>,
    events: mpsc::UnboundedReceiver<Event>,
}

async fn pair(tls: bool) -> Pair {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (client, accepted) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let (server, _) = accepted.unwrap();
    let (tx, mut events) = mpsc::unbounded_channel();
    let io = if tls { Io::Other(Box::new(server)) } else { Io::Tcp(server) };
    tokio::spawn(connection(7, io, Bytes::new(), tx, Arc::new(Stats::new("test".into())), None, false));
    let peer = match events.recv().await {
        Some(Event::Open { peer, .. }) => peer,
        _ => panic!("expected Open"),
    };
    let config = WebSocketConfig::default().max_message_size(None).max_frame_size(None);
    let client = Client::from_raw_socket(client.unwrap(), Role::Client, Some(config)).await;
    Pair { client, peer, events }
}

async fn frame(events: &mut mpsc::UnboundedReceiver<Event>) -> Bytes {
    match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
        Ok(Some(Event::Frame { data, .. })) => data,
        Ok(Some(Event::Close { .. })) => panic!("closed"),
        _ => panic!("expected a frame"),
    }
}

async fn closed(events: &mut mpsc::UnboundedReceiver<Event>) {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
            Ok(Some(Event::Close { .. })) => return,
            Ok(Some(_)) => {}
            _ => panic!("expected Close"),
        }
    }
}

async fn next(client: &mut Client) -> Message {
    tokio::time::timeout(Duration::from_secs(5), client.next()).await.expect("in time").expect("open").expect("valid")
}

#[test]
fn accept_key_matches_the_rfc_example() {
    assert_eq!(accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
}

#[test]
fn headers_and_unmasking() {
    assert_eq!(&header(OP_BINARY, 5).0[..2], &[0x82, 5]);
    assert_eq!(&header(OP_BINARY, 300).0[..4], &[0x82, 126, 1, 44]);
    assert_eq!(header(OP_BINARY, 70_000).1, 10);
    for len in [0, 3, 8, 13, 64] {
        let data: Vec<u8> = (0..len as u8).collect();
        let mask = [1, 2, 3, 4];
        let mut masked: Vec<u8> = data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]).collect();
        unmask(&mut masked, mask);
        assert_eq!(masked, data);
    }
}

#[test]
fn parse_waits_for_whole_frames_and_refuses_bad_ones() {
    // "Hi" masked with 0x37fa213d, binary.
    let frame = [0x82, 0x82, 0x37, 0xfa, 0x21, 0x3d, b'H' ^ 0x37, b'i' ^ 0xfa];
    for cut in 0..frame.len() {
        assert_eq!(parse(&mut BytesMut::from(&frame[..cut]), 100), Parsed::Incomplete);
    }
    let mut buf = BytesMut::from(&frame[..]);
    buf.extend_from_slice(&frame);
    for _ in 0..2 {
        assert_eq!(parse(&mut buf, 100), Parsed::Frame { fin: true, opcode: OP_BINARY, payload: BytesMut::from(&b"Hi"[..]) });
    }
    assert!(buf.is_empty());
    // Unmasked, reserved bits, too big, a fragmented ping.
    assert_eq!(parse(&mut BytesMut::from(&[0x82, 0x02, 1, 2][..]), 100), Parsed::Fault(PROTOCOL_ERROR));
    assert_eq!(parse(&mut BytesMut::from(&[0xc2, 0x80, 0, 0, 0, 0][..]), 100), Parsed::Fault(PROTOCOL_ERROR));
    assert_eq!(parse(&mut BytesMut::from(&[0x82, 0xfe, 0x10, 0x00][..]), 100), Parsed::Fault(TOO_BIG));
    assert_eq!(parse(&mut BytesMut::from(&[0x09, 0x80, 0, 0, 0, 0][..]), 100), Parsed::Fault(PROTOCOL_ERROR));
}

#[tokio::test]
async fn messages_both_ways_fragments_and_pings() {
    for tls in [false, true] {
        let mut p = pair(tls).await;
        p.client.send(Message::Binary(Bytes::from_static(b"hello"))).await.unwrap();
        assert_eq!(&frame(&mut p.events).await[..], b"hello");
        // Text is ignored; fragments come as one message.
        p.client.send(Message::Text("ignored".into())).await.unwrap();
        let parts = [(&b"ab"[..], OpCode::Data(Data::Binary), false), (b"cd", OpCode::Data(Data::Continue), false), (b"e", OpCode::Data(Data::Continue), true)];
        for (data, opcode, fin) in parts {
            p.client.send(Message::Frame(Frame::message(Bytes::from_static(data), opcode, fin))).await.unwrap();
        }
        assert_eq!(&frame(&mut p.events).await[..], b"abcde");

        for len in [5, 300, 70_000] {
            let data: Bytes = (0..len).map(|i| i as u8).collect::<Vec<_>>().into();
            assert_eq!(p.peer.send(data.clone()), Sent::Queued { depth: 0 });
            assert_eq!(next(&mut p.client).await, Message::Binary(data), "tls {tls}");
        }
        p.client.send(Message::Ping(Bytes::from_static(b"p"))).await.unwrap();
        assert_eq!(next(&mut p.client).await, Message::Pong(Bytes::from_static(b"p")));

        p.peer.close();
        assert!(matches!(next(&mut p.client).await, Message::Close(_)));
        closed(&mut p.events).await;
        assert_eq!(p.peer.send(Bytes::from_static(b"late")), Sent::Dropped);
    }
}

#[tokio::test]
async fn too_big_closes_with_1009_and_a_client_close_ends_it() {
    for tls in [false, true] {
        let mut p = pair(tls).await;
        let _ = p.client.send(Message::Binary(vec![0u8; MAX_FRAME_BYTES + 1].into())).await;
        match next(&mut p.client).await {
            Message::Close(Some(c)) => assert_eq!(c.code, CloseCode::Size),
            other => panic!("{other:?}"),
        }
        closed(&mut p.events).await;

        let mut p = pair(tls).await;
        p.client.close(None).await.unwrap();
        closed(&mut p.events).await;
    }
}

/// A client that stops reading: frames queue (partly written ones too), then
/// drop past the outbox; when it reads again it gets every queued frame, whole
/// and in order.
#[tokio::test]
async fn a_slow_client_gets_what_was_queued_in_order() {
    for tls in [false, true] {
        let mut p = pair(tls).await;
        let mut queued = Vec::new();
        let mut dropped = 0;
        for i in 0..3_000u32 {
            let mut data = vec![(i % 251) as u8; 1_000 + (i as usize * 7) % 3_000];
            data[..4].copy_from_slice(&i.to_be_bytes());
            match p.peer.send(data.into()) {
                Sent::Queued { .. } => queued.push(i),
                Sent::Dropped => dropped += 1,
            }
        }
        assert!(dropped > 0, "the outbox should fill (tls {tls})");
        for &i in &queued {
            let Message::Binary(data) = next(&mut p.client).await else { panic!("binary") };
            assert_eq!(u32::from_be_bytes(data[..4].try_into().unwrap()), i);
            assert_eq!(data.len(), 1_000 + (i as usize * 7) % 3_000);
            assert!(data[4..].iter().all(|&b| b == (i % 251) as u8));
        }
    }
}

/// Closing a socket that is backed up queues the close frame's empty payload;
/// writing it must not spin (try_write_vectored of nothing writes 0 bytes)
/// with the outbox locked, which froze the room calling `send`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_backed_up_socket_does_not_spin() {
    let mut p = pair(false).await;
    while p.peer.send(vec![7u8; 4_000].into()) != Sent::Dropped {}
    p.peer.close();
    let read_all = async {
        loop {
            match p.client.next().await {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                Some(Ok(_)) => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read_all).await.expect("the close arrives");
    tokio::time::timeout(Duration::from_secs(5), closed(&mut p.events)).await.expect("the socket ends");
    assert_eq!(p.peer.send(Bytes::from_static(b"late")), Sent::Dropped);
}
