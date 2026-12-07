//! The relay's WebSocket layer, over real sockets on 127.0.0.1: the door
//! (credentials), replacement of a branch's connection, routing and stamping,
//! what happens to frames when a branch drops, and the branch's redial.
use super::*;
use async_trait::async_trait;
use onehall_core::cross::{
    engine::Engine,
    model::{Envelope, Mode},
    runner::{RunState, Runner},
    wire::Ack,
};
use sea_orm::DatabaseConnection;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error as WsError, Message as M},
    MaybeTlsStream, WebSocketStream,
};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

struct Hq {
    hub: Arc<Hub>,
    db: DatabaseConnection,
    url: String,
    hq_id: String,
}

async fn db(name: &str, role: &str) -> (DatabaseConnection, String) {
    let db = onehall_store::testing::fresh_in_memory_db().await.conn;
    let id = store::set_identity(&db, name, role).await.unwrap().hall_id;
    (db, id)
}

/// A headquarters serving `/relay/ws` on a free loopback port.
async fn hq() -> Hq {
    hq_with(None).await
}
async fn hq_with(throttle: Option<u64>) -> Hq {
    let (db, hq_id) = db("hq", "hq").await;
    let mut hub = Hub::with_retry(db.clone(), Duration::from_millis(40));
    if let Some(bps) = throttle {
        hub = hub.throttled(bps);
    }
    let app = axum::Router::new()
        .route("/relay/ws", axum::routing::get(relay_ws))
        .layer(Extension(hub.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/relay/ws", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Hq { hub, db, url, hq_id }
}

#[allow(clippy::result_large_err)]
async fn connect(url: &str, id: &str, secret: &str) -> Result<Client, WsError> {
    let mut req = url.into_client_request().unwrap();
    if !secret.is_empty() {
        req.headers_mut().insert("authorization", format!("Bearer {secret}").parse().unwrap());
    }
    req.headers_mut().insert("x-hall-id", id.parse().unwrap());
    connect_async(req).await.map(|(c, _)| c)
}

fn refused_with(e: WsError) -> u16 {
    match e {
        WsError::Http(r) => r.status().as_u16(),
        other => panic!("expected an HTTP refusal, got {other:?}"),
    }
}

async fn next_wire(c: &mut Client) -> Option<Wire> {
    loop {
        match tokio::time::timeout(Duration::from_secs(3), c.next()).await.ok()?? {
            Ok(M::Text(t)) => return serde_json::from_str(t.as_str()).ok(),
            Ok(M::Binary(b)) => return Wire::decode_binary(&b),
            Ok(M::Close(_)) | Err(_) => return None,
            Ok(_) => continue,
        }
    }
}

async fn put(c: &mut Client, to: &str, frame: Frame) {
    let mut w = Wire::new(to, frame);
    w.from = "forged".into();
    w.from_id = "forged-id".into();
    c.send(M::Text(serde_json::to_string(&w).unwrap().into())).await.unwrap();
}

fn query(qid: &str) -> Frame {
    Frame::Query { qid: qid.into(), what: "members".into() }
}

#[tokio::test]
async fn a_branch_reserves_an_upgrade_only_on_the_current_headquarters_link_when_idle() {
    use axum::http::StatusCode;
    use onehall_core::tasks::runtime::{admission::Gate, Controller};
    use onehall_exec::runtime::ExecRuntime;
    use sea_orm::ConnectionTrait;
    use std::{fs::File, net::SocketAddr};

    let hq = hq().await;
    let (id, secret) = store::register_peer(&hq.db, "update-test").await.unwrap();
    let (branch_db, _) = db("update-test", "branch").await;
    store::save_link(&branch_db, &hq.url, &id, &secret).await.unwrap();
    let branch = Hub::with_retry(branch_db.clone(), Duration::from_millis(40));
    branch.spawn_client();
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join("update.lock");
    let updater = File::create(&lock_path).unwrap();
    let maintenance = Arc::new(crate::maintenance::Maintenance::new(lock_path));
    let gate = Arc::new(Gate::default());
    let host = ExecRuntime::new(branch_db.clone(), dir.path().to_owned(), gate.clone(), None);
    let control = Controller::new(branch_db.clone(), host.clone(), gate, host).unwrap();
    let routes = crate::maintenance::routes(maintenance.clone(), branch_db.clone(), control, branch.clone(), "test-owner".into());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}{}", listener.local_addr().unwrap(), crate::maintenance::PATH);
    tokio::spawn(async move { axum::serve(listener, routes.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    let client = reqwest::Client::new();
    let request = |version| client.post(&url).bearer_auth("test-owner").json(&serde_json::json!({"reserve": version}));
    let expect = env!("CARGO_PKG_VERSION");
    for _ in 0..100 {
        if branch.hq_version().await.as_deref() == Some(expect) { break; }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(branch.hq_version().await.as_deref(), Some(expect));
    assert_eq!(request(Some(expect)).send().await.unwrap().status(), StatusCode::CONFLICT, "updater does not hold installation lock");
    updater.try_lock().unwrap();
    assert_eq!(request(Some("9.9.9")).send().await.unwrap().status(), StatusCode::CONFLICT, "version differs from HQ");
    assert_eq!(client.post(&url).json(&serde_json::json!({"reserve":expect})).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(request(Some(expect)).header("X-Forwarded-For", "127.0.0.1").send().await.unwrap().status(), StatusCode::NOT_FOUND);

    branch_db.execute_unprepared("INSERT INTO hall_cross_queue(item_id,origin_hall,origin_member,request_id,hops,mode,title,body,files,position,status,revision,tier,files_pending,created_at,updated_at) VALUES('fixture','hq','head','fixture',0,'queue','pending','work','[]',1,'queued',1,'all',0,'t','t')").await.unwrap();
    assert_eq!(request(Some(expect)).send().await.unwrap().status(), StatusCode::CONFLICT, "queued work must run first");
    branch_db.execute_unprepared("UPDATE hall_cross_queue SET status='done' WHERE item_id='fixture'").await.unwrap();
    assert_eq!(request(Some(expect)).send().await.unwrap().status(), StatusCode::NO_CONTENT);
    assert!(maintenance.activity().await.is_none());
    drop(updater);
    assert!(maintenance.activity().await.is_some());

    // A stored link replacement disqualifies the still-open old connection.
    store::save_link(&branch_db, "ws://127.0.0.1:1/relay/ws", &id, "replacement").await.unwrap();
    assert!(branch.hq_version().await.is_none());
}

async fn until(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..200 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn the_door_refuses_every_bad_credential() {
    let hq = hq().await;
    let (id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    assert_eq!(refused_with(connect(&hq.url, &id, "").await.err().unwrap()), 401, "no credential");
    assert_eq!(refused_with(connect(&hq.url, &id, "wrong").await.err().unwrap()), 401, "wrong secret");
    assert_eq!(refused_with(connect(&hq.url, "no-such-id", &secret).await.err().unwrap()), 401, "unknown id");
    // Another branch's secret does not open this branch's id.
    let (_other_id, other_secret) = store::register_peer(&hq.db, "other").await.unwrap();
    assert_eq!(refused_with(connect(&hq.url, &id, &other_secret).await.err().unwrap()), 401);
    store::set_peer_enabled(&hq.db, &id, false).await.unwrap();
    assert_eq!(refused_with(connect(&hq.url, &id, &secret).await.err().unwrap()), 401, "disabled");
    assert!(hq.hub.conn_id("br").is_none());
    store::set_peer_enabled(&hq.db, &id, true).await.unwrap();
    assert!(connect(&hq.url, &id, &secret).await.is_ok(), "enabled again");
}

#[tokio::test]
async fn a_branch_role_server_has_no_relay() {
    let (db, _) = db("br", "branch").await;
    let hub = Hub::new(db.clone());
    let app = axum::Router::new().route("/relay/ws", axum::routing::get(relay_ws)).layer(Extension(hub));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/relay/ws", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(refused_with(connect(&url, "x", "y").await.err().unwrap()), 404);
}

#[tokio::test]
async fn a_branch_is_greeted_and_every_frame_is_stamped_by_the_link() {
    let hq = hq().await;
    let (id_a, sec_a) = store::register_peer(&hq.db, "a").await.unwrap();
    let (id_b, sec_b) = store::register_peer(&hq.db, "b").await.unwrap();
    let mut a = connect(&hq.url, &id_a, &sec_a).await.unwrap();
    let mut b = connect(&hq.url, &id_b, &sec_b).await.unwrap();
    let hello = next_wire(&mut a).await.unwrap();
    assert!(matches!(&hello.frame, Frame::Hello { name, version } if name == "hq" && version.as_deref() == Some(env!("CARGO_PKG_VERSION"))));
    assert_eq!((hello.from.as_str(), hello.from_id.as_str()), ("hq", hq.hq_id.as_str()));
    next_wire(&mut b).await.unwrap();
    // `a` claims to be someone else; `b` sees who the link says it is.
    put(&mut a, "b", query("q1")).await;
    let got = next_wire(&mut b).await.unwrap();
    assert_eq!((got.from.as_str(), got.from_id.as_str(), got.to.as_str()), ("a", id_a.as_str(), "b"));
    assert!(matches!(got.frame, Frame::Query { ref qid, .. } if qid == "q1"));
}

#[tokio::test]
async fn a_new_connection_for_the_same_branch_replaces_the_old_one() {
    let hq = hq().await;
    let (id_a, sec_a) = store::register_peer(&hq.db, "a").await.unwrap();
    let (id_b, sec_b) = store::register_peer(&hq.db, "b").await.unwrap();
    let mut old = connect(&hq.url, &id_a, &sec_a).await.unwrap();
    next_wire(&mut old).await.unwrap();
    let first = hq.hub.conn_id("a").unwrap();
    let mut new = connect(&hq.url, &id_a, &sec_a).await.unwrap();
    next_wire(&mut new).await.unwrap();
    assert_ne!(hq.hub.conn_id("a").unwrap(), first);
    // The old socket is told to go, and sends nothing more that counts.
    assert!(next_wire(&mut old).await.is_none(), "the replaced connection is closed");
    let mut b = connect(&hq.url, &id_b, &sec_b).await.unwrap();
    next_wire(&mut b).await.unwrap();
    put(&mut b, "a", query("to-a")).await;
    let got = next_wire(&mut new).await.unwrap();
    assert!(matches!(got.frame, Frame::Query { ref qid, .. } if qid == "to-a"));
    // The old connection ending does not unregister the new one.
    drop(old);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(hq.hub.conn_id("a").is_some());
    put(&mut b, "a", query("again")).await;
    assert!(next_wire(&mut new).await.is_some());
}

fn dispatch_frame(request_id: &str) -> Frame {
    Frame::Dispatch {
        env: Envelope {
            request_id: request_id.into(),
            origin_hall: "x".into(),
            origin_hall_id: String::new(),
            origin_member: "m".into(),
            target_hall: "b".into(),
            target_member: String::new(),
            hops: 1,
            mode: Mode::Queue,
            title: "t".into(),
            body: "b".into(),
            files: vec![],
        },
    }
}

#[tokio::test]
async fn work_for_a_branch_that_dropped_is_answered_at_once_as_offline_and_an_unknown_name_as_final() {
    let hq = hq().await;
    let (id_a, sec_a) = store::register_peer(&hq.db, "a").await.unwrap();
    let (id_b, sec_b) = store::register_peer(&hq.db, "b").await.unwrap();
    let mut a = connect(&hq.url, &id_a, &sec_a).await.unwrap();
    let mut b = connect(&hq.url, &id_b, &sec_b).await.unwrap();
    next_wire(&mut a).await.unwrap();
    next_wire(&mut b).await.unwrap();
    drop(b);
    until("b to be unregistered", || hq.hub.conn_id("b").is_none()).await;
    put(&mut a, "b", dispatch_frame("r-1")).await;
    let back = next_wire(&mut a).await.unwrap();
    match back.frame {
        Frame::Refused { request_id, code, .. } => assert_eq!((request_id.as_str(), code.as_str()), ("r-1", "offline")),
        other => panic!("{other:?}"),
    }
    assert_eq!(back.from, "hq");
    // A name nobody registered is a final answer.
    put(&mut a, "nobody-here", dispatch_frame("r-2")).await;
    match next_wire(&mut a).await.unwrap().frame {
        Frame::Refused { request_id, code, .. } => assert_eq!((request_id.as_str(), code.as_str()), ("r-2", "unknown_hall")),
        other => panic!("{other:?}"),
    }
    // A frame that is not a dispatch has nobody to tell and is dropped quietly.
    put(&mut a, "b", query("nobody")).await;
    assert!(tokio::time::timeout(Duration::from_millis(300), a.next()).await.is_err());
}

#[tokio::test]
async fn the_headquarters_cannot_send_to_an_absent_branch_and_can_once_it_is_back() {
    let hq = hq().await;
    let (id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    let w = || Wire::new("br", query("hq-q"));
    assert!(hq.hub.send(w()).await.is_err(), "never connected");
    let mut c = connect(&hq.url, &id, &secret).await.unwrap();
    next_wire(&mut c).await.unwrap();
    hq.hub.send(w()).await.unwrap();
    let got = next_wire(&mut c).await.unwrap();
    assert_eq!((got.from.as_str(), got.from_id.as_str()), ("hq", hq.hq_id.as_str()));
    drop(c);
    until("the branch to be unregistered", || hq.hub.conn_id("br").is_none()).await;
    assert!(hq.hub.send(w()).await.is_err(), "dropped");
    let mut c = connect(&hq.url, &id, &secret).await.unwrap();
    next_wire(&mut c).await.unwrap();
    hq.hub.send(w()).await.unwrap();
    assert!(matches!(next_wire(&mut c).await.unwrap().frame, Frame::Query { .. }));
}

struct Idle;
#[async_trait]
impl Runner for Idle {
    async fn head(&self) -> Result<Option<String>, onehall_core::error::HallError> {
        Ok(None)
    }
    async fn start(&self, _: &str, _: &str, _: &str, _: &str) -> Result<String, onehall_core::error::HallError> {
        unreachable!("the headquarters in this test only sends")
    }
    async fn state(&self, _: &str) -> Result<RunState, onehall_core::error::HallError> {
        Ok(RunState::Running)
    }
    async fn cancel(&self, _: &str) -> Result<(), onehall_core::error::HallError> {
        Ok(())
    }
    async fn steer(&self, _: &str, _: &str) -> Result<bool, onehall_core::error::HallError> {
        Ok(false)
    }
}

/// A dispatch sent while the branch is connected but lost with the connection
/// (never acknowledged) stays `sending` and goes out again, with the same
/// request id, when the branch is back; the ack then settles it exactly once.
#[tokio::test]
async fn a_dispatch_lost_with_the_connection_is_sent_again_on_return_and_settles_once() {
    let hq = hq().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(hq.db.clone(), Arc::new(Idle), hq.hub.clone(), dir.path().to_path_buf());
    hq.hub.attach(engine.clone());
    let (id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    let mut c = connect(&hq.url, &id, &secret).await.unwrap();
    next_wire(&mut c).await.unwrap();

    let row = engine
        .dispatch(onehall_core::cross::engine::Outgoing {
            origin_member: "boss".into(),
            origin_session: None,
            origin_cwd: None,
            target_hall: "br".into(),
            target_member: String::new(),
            mode: Mode::Queue,
            title: "job".into(),
            body: "do it".into(),
            files: vec![],
            uploads: vec![],
            parent_item: None,
            request_id: Some("inflight-1".into()),
        })
        .await
        .unwrap();
    assert_eq!(row.status, "sending");
    let seen = next_wire(&mut c).await.unwrap();
    assert!(matches!(&seen.frame, Frame::Dispatch { env } if env.request_id == "inflight-1" && env.origin_hall == "hq" && env.origin_hall_id == hq.hq_id));
    // The connection dies before any ack.
    drop(c);
    until("the branch to be unregistered", || hq.hub.conn_id("br").is_none()).await;
    engine.tick().await.unwrap();
    let row = engine.status("inflight-1").await.unwrap();
    assert_eq!(row.status, "sending", "nothing was lost, nothing settled: {row:?}");
    assert!(row.reason.starts_with("offline"), "the owner can see why it waits: {}", row.reason);

    let mut c = connect(&hq.url, &id, &secret).await.unwrap();
    next_wire(&mut c).await.unwrap();
    engine.tick().await.unwrap();
    let again = next_wire(&mut c).await.unwrap();
    assert!(matches!(&again.frame, Frame::Dispatch { env } if env.request_id == "inflight-1"));
    put(&mut c, "@hq", Frame::DispatchAck { request_id: "inflight-1".into(), ack: Ack::Accepted { status: "queued".into() } }).await;
    for _ in 0..100 {
        if engine.status("inflight-1").await.unwrap().status == "queued" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(engine.status("inflight-1").await.unwrap().status, "queued");
    // A second ack (a late duplicate) changes nothing and does not break.
    put(&mut c, "@hq", Frame::DispatchAck { request_id: "inflight-1".into(), ack: Ack::Accepted { status: "queued".into() } }).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(engine.status("inflight-1").await.unwrap().status, "queued");
    // Settled: the next tick does not send it again.
    engine.tick().await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), c.next()).await.is_err());
}

#[tokio::test]
async fn a_branch_redials_after_being_cut_off_and_stays_out_while_disabled() {
    let hq = hq().await;
    let (id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    let (bdb, _) = db("br", "branch").await;
    store::save_link(&bdb, &hq.url, &id, &secret).await.unwrap();
    let branch = Hub::with_retry(bdb, Duration::from_millis(40));
    branch.spawn_client();
    until("the branch to connect", || hq.hub.conn_id("br").is_some() && branch.uplink_up()).await;
    assert!(branch.online().contains(&"@hq".to_owned()));
    let first = hq.hub.conn_id("br").unwrap();

    // Cut off (as when the network drops): it dials again by itself.
    assert!(hq.hub.kick("br"));
    until("the branch to be back on a new connection", || hq.hub.conn_id("br").is_some_and(|c| c != first)).await;
    until("the uplink to be up again", || branch.uplink_up()).await;

    // Disabled: cut off, and the door stays shut however often it knocks.
    store::set_peer_enabled(&hq.db, &id, false).await.unwrap();
    hq.hub.kick("br");
    until("the branch to be out", || hq.hub.conn_id("br").is_none() && !branch.uplink_up()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(hq.hub.conn_id("br").is_none());
    assert!(!branch.uplink_up());

    store::set_peer_enabled(&hq.db, &id, true).await.unwrap();
    until("the branch to return once enabled", || hq.hub.conn_id("br").is_some() && branch.uplink_up()).await;
}

fn chunk(offset: u64, bytes: usize) -> Wire {
    Wire::new("b", Frame::XferChunk { xfer_id: "x1".into(), offset }).with_payload(vec![7u8; bytes])
}

#[tokio::test]
async fn bytes_cross_the_relay_as_they_are_and_in_order() {
    let hq = hq().await;
    let (id_a, sec_a) = store::register_peer(&hq.db, "a").await.unwrap();
    let (id_b, sec_b) = store::register_peer(&hq.db, "b").await.unwrap();
    let mut a = connect(&hq.url, &id_a, &sec_a).await.unwrap();
    let mut b = connect(&hq.url, &id_b, &sec_b).await.unwrap();
    next_wire(&mut a).await.unwrap();
    next_wire(&mut b).await.unwrap();
    for i in 0..5u64 {
        let w = chunk(i * 1000, 1000 + i as usize);
        a.send(M::Binary(w.encode_binary().unwrap().into())).await.unwrap();
    }
    for i in 0..5u64 {
        let got = next_wire(&mut b).await.unwrap();
        assert_eq!(got.from, "a", "stamped by the link");
        assert!(matches!(got.frame, Frame::XferChunk { offset, .. } if offset == i * 1000));
        assert_eq!(got.payload.len(), 1000 + i as usize);
        assert!(got.payload.iter().all(|b| *b == 7));
    }
}

#[tokio::test]
async fn a_stop_overtakes_a_big_transfer_on_a_slow_link() {
    // 256 KiB/s; 24 pieces of 64 KiB would take six seconds.
    let hq = hq_with(Some(256 * 1024)).await;
    let (id_b, sec_b) = store::register_peer(&hq.db, "b").await.unwrap();
    let mut b = connect(&hq.url, &id_b, &sec_b).await.unwrap();
    next_wire(&mut b).await.unwrap();
    use onehall_core::cross::engine::Net;
    for i in 0..24u64 {
        hq.hub.send(chunk(i * 65536, 65536)).await.unwrap();
    }
    hq.hub.send(Wire::new("b", Frame::Cancel { request_id: "stop-me".into() })).await.unwrap();
    let t = std::time::Instant::now();
    let mut before = 0;
    loop {
        let w = next_wire(&mut b).await.unwrap();
        if matches!(w.frame, Frame::Cancel { .. }) {
            break;
        }
        before += 1;
    }
    assert!(before <= 3, "{before} pieces went first");
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

/// A runner that only records what it was asked to start.
struct Recording(std::sync::Mutex<Vec<String>>);
#[async_trait]
impl Runner for Recording {
    async fn head(&self) -> Result<Option<String>, onehall_core::error::HallError> {
        Ok(Some("m1".into()))
    }
    async fn start(&self, _: &str, _: &str, prompt: &str, _: &str) -> Result<String, onehall_core::error::HallError> {
        self.0.lock().unwrap().push(prompt.to_owned());
        Ok("task-1".into())
    }
    async fn state(&self, _: &str) -> Result<RunState, onehall_core::error::HallError> {
        Ok(RunState::Running)
    }
    async fn cancel(&self, _: &str) -> Result<(), onehall_core::error::HallError> {
        Ok(())
    }
    async fn steer(&self, _: &str, _: &str) -> Result<bool, onehall_core::error::HallError> {
        Ok(false)
    }
}

/// A file crosses a real relay on a slow link; the link is cut twice; the file
/// goes on from what the receiver holds and arrives whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_survives_the_relay_being_cut_twice_and_arrives_whole() {
    use onehall_core::cross::{engine::Outgoing, xfer::Limits};
    use sha2::{Digest, Sha256};
    let limits = Limits {
        chunk: 128 * 1024,
        window: 512 * 1024,
        stall: Duration::from_millis(600),
        partial_ttl: Duration::from_secs(60),
        ..Limits::default()
    };
    // The headquarters writes 1 MiB/s: the 6 MiB file takes six seconds.
    let hq = hq_with(Some(1024 * 1024)).await;
    let hq_dir = tempfile::tempdir().unwrap();
    let hq_engine = Engine::with_limits(hq.db.clone(), Arc::new(Idle), hq.hub.clone(), hq_dir.path().join("data"), limits.clone());
    hq.hub.attach(hq_engine.clone());
    let (id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    let (bdb, _) = db("br", "branch").await;
    store::save_link(&bdb, &hq.url, &id, &secret).await.unwrap();
    store::grant(&bdb, "hq", None, None).await.unwrap();
    let branch = Hub::with_retry(bdb.clone(), Duration::from_millis(40));
    let runner = Arc::new(Recording(Default::default()));
    let br_dir = tempfile::tempdir().unwrap();
    let br_engine = Engine::with_limits(bdb, runner.clone(), branch.clone(), br_dir.path().join("data"), limits);
    branch.attach(br_engine.clone());
    branch.spawn_client();
    for e in [hq_engine.clone(), br_engine.clone()] {
        tokio::spawn(async move {
            loop {
                let _ = e.tick().await;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
    }
    until("the branch to connect", || hq.hub.conn_id("br").is_some() && branch.uplink_up()).await;

    let data: Vec<u8> = (0..6 * 1024 * 1024u32).map(|i| (i % 253) as u8).collect();
    let sha = format!("{:x}", Sha256::digest(&data));
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("big.bin"), &data).unwrap();
    hq_engine
        .dispatch(Outgoing {
            origin_member: "boss".into(),
            origin_session: None,
            origin_cwd: Some(cwd.path().to_path_buf()),
            target_hall: "br".into(),
            target_member: String::new(),
            mode: Mode::Queue,
            title: "big".into(),
            body: "read it".into(),
            files: vec!["big.bin".into()],
            uploads: vec![],
            parent_item: None,
            request_id: Some("big-1".into()),
        })
        .await
        .unwrap();
    let held = || {
        let e = br_engine.clone();
        async move { e.xfers().view(10).await.unwrap().first().map(|v| v.offset).unwrap_or(0) }
    };
    let mut cuts = Vec::new();
    for want in [1024 * 1024u64, 3 * 1024 * 1024] {
        for _ in 0..400 {
            if held().await >= want {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let at = held().await;
        assert!(at >= want && at < 6 * 1024 * 1024, "cut mid-way, at {at}");
        hq.hub.kick("br");
        cuts.push(at);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(held().await >= at, "what the receiver holds is never given back");
    }
    for _ in 0..800 {
        if !runner.0.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let prompt = runner.0.lock().unwrap().first().cloned().expect("the work started after the file was whole");
    let path = prompt.lines().find(|l| l.starts_with("- ")).unwrap().trim_start_matches("- ");
    assert_eq!(format!("{:x}", Sha256::digest(std::fs::read(path).unwrap())), sha);
    assert!(cuts[1] > cuts[0], "the second cut came later in the file: {cuts:?}");
}

#[tokio::test]
async fn the_linked_branch_keeps_its_id_and_adopts_the_headquarters_rename() {
    let hq = hq().await;
    let (peer_id, secret) = store::register_peer(&hq.db, "br").await.unwrap();
    let (branch_db, identity) = db("br", "branch").await;
    store::save_link(&branch_db, &hq.url, &peer_id, &secret).await.unwrap();
    let branch = Hub::with_retry(branch_db.clone(), Duration::from_millis(40));
    branch.spawn_client();
    until("old name connects", || hq.hub.conn_id("br").is_some()).await;

    store::rename_peer(&hq.db, &peer_id, "renamed").await.unwrap();
    hq.hub.kick("br");
    until("new name reconnects", || hq.hub.conn_id("renamed").is_some()).await;
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let me = store::identity(&branch_db).await.unwrap().unwrap();
            assert_eq!(me.hall_id, identity);
            if me.name == "renamed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }).await.expect("branch should adopt the registered name");
}
