//! End-to-end test: two engines in one process talk over real TLS on
//! localhost. Covers pairing (including a wrong code), layout sync, edge
//! switching, input forwarding and returning to the local machine.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use smk_core::clipboard::{Clip, FakeClipboard};
use smk_core::engine::{Command, EngineHandle, StartOptions, UiPairing, UiState};
use smk_core::input::CapturedEvent;
use smk_core::layout::{Direction, Layout, Placement};
use smk_core::protocol::{ClipboardData, Hello, InputEvent, Message, Os, Rect, PROTOCOL_VERSION};
use smk_core::protocol::write_frame;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

/// A test's temporary folder, deleted when the test ends (even if it fails).
struct Tmp(std::path::PathBuf);

impl Tmp {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("smk-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn join(&self, name: &str) -> std::path::PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn engine(tmp: &Tmp, port: u16, screen: Rect) -> (EngineHandle, UnboundedReceiver<InputEvent>) {
    engine_with_clipboard(tmp, port, screen, &FakeClipboard::default()).await
}

async fn engine_with_clipboard(tmp: &Tmp, port: u16, screen: Rect, clip: &FakeClipboard) -> (EngineHandle, UnboundedReceiver<InputEvent>) {
    let dir = tmp.join(&format!("node-{port}"));
    let downloads = dir.join("downloads");
    let (tx, rx) = unbounded_channel();
    let opts = StartOptions {
        config_dir: dir,
        port: Some(port),
        os_input: false,
        clipboard: false,
        fake_clipboard: Some(clip.clone()),
        discovery: false,
        screen: Some(screen),
        inject_sink: Some(tx),
        read_only: false,
        download_root: Some(downloads),
    };
    let h = smk_core::start(opts, Arc::new(|| {})).await.expect("engine starts");
    (h, rx)
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

async fn next_event(rx: &mut UnboundedReceiver<InputEvent>) -> InputEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("event in time")
        .expect("channel open")
}

fn peer<'a>(s: &'a UiState, name: &str) -> Option<&'a smk_core::engine::UiPeer> {
    s.peers.iter().find(|p| p.name == name)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pair_sync_layout_and_forward_input() {
    let tmp = Tmp::new();
    let screen_a = Rect { x: 0.0, y: 0.0, w: 1000.0, h: 800.0 };
    let screen_b = Rect { x: 0.0, y: 0.0, w: 1920.0, h: 1080.0 };
    let (a, _rx_a) = engine(&tmp, 25811, screen_a).await;
    let (b, mut rx_b) = engine(&tmp, 25812, screen_b).await;
    a.send(Command::SetName("alpha".into()));
    b.send(Command::SetName("beta".into()));
    wait_until("names applied", || a.state().me.name == "alpha" && b.state().me.name == "beta").await;

    // Connect A -> B by address.
    a.send(Command::Connect("127.0.0.1:25812".into()));
    wait_until("both see each other", || {
        peer(&a.state(), "beta").is_some_and(|p| p.connected)
            && peer(&b.state(), "alpha").is_some_and(|p| p.connected)
    })
    .await;
    assert!(!peer(&a.state(), "beta").unwrap().trusted);

    // Pairing: B shows a code, A types it.
    let b_id = b.state().me.node_id;
    let a_id = a.state().me.node_id;
    a.send(Command::Pair(b_id));
    allow(&b, a_id).await;
    let mut code = String::new();
    wait_until("B shows code", || {
        if let Some(UiPairing::ShowCode { code: c }) = peer(&b.state(), "alpha").and_then(|p| p.pairing.clone()) {
            code = c;
            true
        } else {
            false
        }
    })
    .await;

    // A wrong code is rejected.
    let wrong = if code == "000000" { "111111" } else { "000000" };
    a.send(Command::SubmitCode(b_id, wrong.into()));
    wait_until("wrong code error", || {
        matches!(
            peer(&a.state(), "beta").and_then(|p| p.pairing.clone()),
            Some(UiPairing::EnterCode { error: Some(_) })
        )
    })
    .await;

    a.send(Command::SubmitCode(b_id, code.clone()));
    wait_until("both trusted", || {
        peer(&a.state(), "beta").is_some_and(|p| p.trusted)
            && peer(&b.state(), "alpha").is_some_and(|p| p.trusted)
    })
    .await;

    // Layout: B to the right of A, then check it reached B.
    a.send(Command::SetLayout(Layout {
        version: 0,
        placements: vec![
            Placement { node_id: a_id, name: "alpha".into(), x: 0, y: 0 },
            Placement { node_id: b_id, name: "beta".into(), x: 1, y: 0 },
        ],
    }));
    wait_until("layout synced to B", || {
        let l = b.state().layout;
        l.position(a_id) == Some((0, 0)) && l.position(b_id) == Some((1, 0))
    })
    .await;

    // Push against A's right edge -> cursor enters B at its left edge,
    // at the same relative height (400/800 -> 540/1080).
    a.simulate_input(CapturedEvent::Motion { x: 999.0, y: 400.0, dx: 5.0, dy: 0.0 });
    match next_event(&mut rx_b).await {
        InputEvent::MouseMove { x, y } => {
            assert!(x <= 2.0, "entered at left edge, got x={x}");
            assert!((y - 540.0).abs() < 1.0, "relative height kept, got y={y}");
        }
        other => panic!("expected MouseMove, got {other:?}"),
    }
    wait_until("A is controlling B", || a.state().controlling.as_deref() == Some("beta")).await;

    // Motion and keys are forwarded.
    a.simulate_input(CapturedEvent::Motion { x: f64::NAN, y: f64::NAN, dx: 100.0, dy: 20.0 });
    match next_event(&mut rx_b).await {
        InputEvent::MouseMove { x, y } => {
            assert!((x - 101.0).abs() < 1.5 && (y - 560.0).abs() < 1.5, "got {x},{y}");
        }
        other => panic!("expected MouseMove, got {other:?}"),
    }
    a.simulate_input(CapturedEvent::Key { code: 30, down: true });
    assert_eq!(next_event(&mut rx_b).await, InputEvent::Key { code: 30, down: true });

    // Moving back past B's left edge returns control to A and releases the
    // key still held on B.
    a.simulate_input(CapturedEvent::Motion { x: f64::NAN, y: f64::NAN, dx: -500.0, dy: 0.0 });
    assert_eq!(next_event(&mut rx_b).await, InputEvent::Key { code: 30, down: false });
    wait_until("control back on A", || a.state().controlling.is_none()).await;
    wait_until("B no longer controlled", || b.state().controlled_by.is_none()).await;

    // Unpairing removes trust on A and B's machine from A's layout.
    a.send(Command::Unpair(b_id));
    wait_until("unpaired", || {
        !peer(&a.state(), "beta").is_some_and(|p| p.trusted) && a.state().layout.position(b_id).is_none()
    })
    .await;
    // …and B is told.
    wait_until("unpaired on B too", || !peer(&b.state(), "alpha").is_some_and(|p| p.trusted) && b.state().layout.position(a_id).is_none()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejecting_pairing_clears_both_sides() {
    let tmp = Tmp::new();
    let screen = Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 };
    let (a, _ra) = engine(&tmp, 25821, screen).await;
    let (b, _rb) = engine(&tmp, 25822, screen).await;
    a.send(Command::SetName("alpha".into()));
    b.send(Command::SetName("beta".into()));
    a.send(Command::Connect("127.0.0.1:25822".into()));
    wait_until("connected", || {
        peer(&a.state(), "beta").is_some_and(|p| p.connected) && peer(&b.state(), "alpha").is_some_and(|p| p.connected)
    })
    .await;
    let (a_id, b_id) = (a.state().me.node_id, b.state().me.node_id);
    a.send(Command::Pair(b_id));
    allow(&b, a_id).await;
    wait_until("B shows code", || showing_code(&b, a_id)).await;

    // B rejects: A must stop waiting for a code.
    b.send(Command::CancelPair(a_id));
    wait_until("A no longer pairing", || peer(&a.state(), "beta").is_some_and(|p| p.pairing.is_none())).await;
    assert!(!peer(&a.state(), "beta").unwrap().trusted);
    assert!(!peer(&b.state(), "alpha").unwrap().trusted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_or_closed_machines_decline_pairing() {
    let tmp = Tmp::new();
    let screen = Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 };
    let (a, _ra) = engine(&tmp, 25851, screen).await;
    let (b, _rb) = engine(&tmp, 25852, screen).await;
    a.send(Command::SetName("alpha".into()));
    b.send(Command::SetName("beta".into()));
    a.send(Command::Connect("127.0.0.1:25852".into()));
    wait_until("connected", || {
        peer(&a.state(), "beta").is_some_and(|p| p.connected) && peer(&b.state(), "alpha").is_some_and(|p| p.connected)
    })
    .await;
    let (a_id, b_id) = (a.state().me.node_id, b.state().me.node_id);
    let declined = |s: &UiState| peer(s, "beta").is_some_and(|p| matches!(p.pairing, Some(UiPairing::Declined)));

    // B blocks A: A's request is declined, B never shows a code, and A
    // disappears from B's list into the blocked list.
    b.send(Command::Block(a_id));
    wait_until("A blocked on B", || b.state().blocked.iter().any(|x| x.node_id == a_id && x.online)).await;
    assert!(peer(&b.state(), "alpha").is_none());
    a.send(Command::Pair(b_id));
    wait_until("A sees decline", || declined(&a.state())).await;
    assert!(b.state().peers.iter().all(|p| p.pairing.is_none()));

    // Unblocked, but pairing requests switched off: still declined.
    a.send(Command::CancelPair(b_id));
    b.send(Command::Unblock(a_id));
    let mut settings = b.state().settings.clone();
    settings.accept_pairing = false;
    b.send(Command::SetSettings(settings.clone()));
    wait_until("A back in B's list", || peer(&b.state(), "alpha").is_some() && b.state().blocked.is_empty()).await;
    wait_until("A idle", || peer(&a.state(), "beta").is_some_and(|p| p.pairing.is_none())).await;
    a.send(Command::Pair(b_id));
    wait_until("A sees decline again", || declined(&a.state())).await;

    // Switched back on: B shows the code as usual.
    a.send(Command::CancelPair(b_id));
    settings.accept_pairing = true;
    b.send(Command::SetSettings(settings));
    wait_until("A idle again", || peer(&a.state(), "beta").is_some_and(|p| p.pairing.is_none())).await;
    a.send(Command::Pair(b_id));
    allow(&b, a_id).await;
    wait_until("B shows code", || showing_code(&b, a_id)).await;
}

fn pairing_of(h: &EngineHandle, node: uuid::Uuid) -> Option<UiPairing> {
    h.state().peers.iter().find(|p| p.node_id == node).and_then(|p| p.pairing.clone())
}

fn showing_code(h: &EngineHandle, node: uuid::Uuid) -> bool {
    matches!(pairing_of(h, node), Some(UiPairing::ShowCode { .. }))
}

/// The user clicks Allow on `h` once `node` asks to pair.
async fn allow(h: &EngineHandle, node: uuid::Uuid) {
    wait_until("asked to allow pairing", || matches!(pairing_of(h, node), Some(UiPairing::Asking))).await;
    h.send(Command::AllowPair(node));
}

/// Connect and pair two engines, with B placed to the right of A.
async fn paired(tmp: &Tmp, pa: u16, pb: u16) -> (EngineHandle, EngineHandle, UnboundedReceiver<InputEvent>) {
    let (a, b, rb, _, _) = paired_via(tmp, pa, pb, pb).await;
    (a, b, rb)
}

/// Same, with A connecting to port `via`, and returning both clipboards.
async fn paired_via(tmp: &Tmp, pa: u16, pb: u16, via: u16) -> (EngineHandle, EngineHandle, UnboundedReceiver<InputEvent>, FakeClipboard, FakeClipboard) {
    let screen = Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 };
    let (ca, cb) = (FakeClipboard::default(), FakeClipboard::default());
    let (a, _ra) = engine_with_clipboard(tmp, pa, screen, &ca).await;
    let (b, rb) = engine_with_clipboard(tmp, pb, screen, &cb).await;
    a.send(Command::SetName("alpha".into()));
    b.send(Command::SetName("beta".into()));
    a.send(Command::Connect(format!("127.0.0.1:{via}")));
    wait_until("connected", || {
        peer(&a.state(), "beta").is_some_and(|p| p.connected) && peer(&b.state(), "alpha").is_some_and(|p| p.connected)
    })
    .await;
    let (a_id, b_id) = (a.state().me.node_id, b.state().me.node_id);
    a.send(Command::Pair(b_id));
    allow(&b, a_id).await;
    let mut code = String::new();
    wait_until("code", || match peer(&b.state(), "alpha").and_then(|p| p.pairing.clone()) {
        Some(UiPairing::ShowCode { code: c }) => {
            code = c;
            true
        }
        _ => false,
    })
    .await;
    a.send(Command::SubmitCode(b_id, code));
    wait_until("trusted", || peer(&b.state(), "alpha").is_some_and(|p| p.trusted)).await;
    a.send(Command::SetLayout(Layout {
        version: 0,
        placements: vec![
            Placement { node_id: a_id, name: "alpha".into(), x: 0, y: 0 },
            Placement { node_id: b_id, name: "beta".into(), x: 1, y: 0 },
        ],
    }));
    wait_until("layout", || b.state().layout.position(b_id) == Some((1, 0))).await;
    (a, b, rb, ca, cb)
}

fn transfer_on(s: &UiState, incoming: bool) -> Option<smk_core::engine::UiTransfer> {
    s.transfers.iter().find(|t| t.incoming == incoming).cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copied_folder_streams_only_when_pasted() {
    let tmp = Tmp::new();
    use smk_core::engine::TransferState;
    use smk_core::keymap::ev;
    let (a, b, mut rb) = paired(&tmp, 25831, 25832).await;

    // A folder with a multi-chunk file.
    let src = tmp.join("src").join("Album");
    std::fs::create_dir_all(src.join("raw")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(src.join("raw/photo.bin"), &big).unwrap();
    std::fs::write(src.join("notes.txt"), b"hi").unwrap();

    a.send(Command::OfferFiles(vec![src.clone()]));
    // B only gets the list for now.
    wait_until("B has a pending offer", || {
        transfer_on(&b.state(), true).is_some_and(|t| t.state == TransferState::Pending && t.label == "Album" && t.files == 2)
    })
    .await;

    // Moving the cursor onto B doesn't fetch anything…
    a.simulate_input(CapturedEvent::Motion { x: 1279.0, y: 300.0, dx: 5.0, dy: 0.0 });
    wait_until("controlling B", || a.state().controlling.as_deref() == Some("beta")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(transfer_on(&b.state(), true).unwrap().state, TransferState::Pending);
    while rb.try_recv().is_ok() {}

    // …pasting there does, and the paste keystroke itself is held back.
    let m = if cfg!(target_os = "macos") { ev::LEFTMETA } else { ev::LEFTCTRL };
    for (code, down) in [(m, true), (ev::V, true), (ev::V, false), (m, false)] {
        a.simulate_input(CapturedEvent::Key { code, down });
    }
    wait_until("download finished", || transfer_on(&b.state(), true).is_some_and(|t| t.state == TransferState::Done)).await;
    wait_until("upload shown as done", || transfer_on(&a.state(), false).is_some_and(|t| t.state == TransferState::Done)).await;
    let mut keys = Vec::new();
    while let Ok(e) = rb.try_recv() {
        if let InputEvent::Key { code, down } = e {
            keys.push((code, down));
        }
    }
    assert_eq!(keys, vec![(m, true), (m, false)], "V must not reach B");

    let t = transfer_on(&b.state(), true).unwrap();
    assert_eq!(t.done, t.total);
    assert_eq!(t.total, big.len() as u64 + 2);
    assert_eq!(t.paths.len(), 1);
    assert_eq!(std::fs::read(std::path::Path::new(&t.paths[0]).join("raw/photo.bin")).unwrap(), big);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn save_to_folder_keeps_existing_files() {
    let tmp = Tmp::new();
    use smk_core::engine::TransferState;
    let (a, b, _rb) = paired(&tmp, 25861, 25862).await;
    let root = tmp.join("save");
    let src = root.join("src");
    let dst = root.join("external disk");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    std::fs::write(src.join("movie.mov"), b"new movie").unwrap();
    std::fs::write(dst.join("movie.mov"), b"old movie").unwrap();

    a.send(Command::OfferFiles(vec![src.join("movie.mov")]));
    let mut id = None;
    wait_until("offer", || {
        id = transfer_on(&b.state(), true).map(|t| t.id);
        id.is_some()
    })
    .await;
    b.send(Command::SaveTransferTo(id.unwrap(), dst.clone()));
    wait_until("saved", || transfer_on(&b.state(), true).is_some_and(|t| t.state == TransferState::Done)).await;
    let t = transfer_on(&b.state(), true).unwrap();
    assert_eq!(t.paths, vec![dst.join("movie 2.mov").display().to_string()]);
    assert_eq!(std::fs::read(dst.join("movie.mov")).unwrap(), b"old movie");
    assert_eq!(std::fs::read(dst.join("movie 2.mov")).unwrap(), b"new movie");
    // Nothing left behind but the two movies.
    assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 2);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_download_stops_it() {
    let tmp = Tmp::new();
    use smk_core::engine::TransferState;
    let (a, b, _rb) = paired(&tmp, 25841, 25842).await;
    let src = tmp.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("huge.bin");
    // Big sparse file: instant to create, far too big to finish in the test.
    // Capped by free space, since the receiver refuses what won't fit (CI
    // runners can have less than 20 GB free). NTFS doesn't create sparse
    // files, so the source itself also uses that much space there.
    let free = fs4::available_space(&src).unwrap();
    let size = (free / 4).min(20_000_000_000);
    std::fs::File::create(&file).unwrap().set_len(size).unwrap();

    a.send(Command::OfferFiles(vec![file]));
    let mut id = None;
    wait_until("offer", || {
        id = transfer_on(&b.state(), true).map(|t| t.id);
        id.is_some()
    })
    .await;
    b.send(Command::StartTransfer(id.unwrap()));
    wait_until("some progress", || {
        let t = transfer_on(&b.state(), true);
        assert!(t.as_ref().is_none_or(|t| t.error.is_none()), "transfer failed: {:?}", t.map(|t| t.error.clone()));
        t.is_some_and(|t| t.done > 0)
    })
    .await;
    b.send(Command::CancelTransfer(id.unwrap()));
    wait_until("cancelled", || transfer_on(&b.state(), true).is_some_and(|t| t.state == TransferState::Cancelled)).await;
    let done = transfer_on(&b.state(), true).unwrap().done;
    assert!(done < size);
}

/// Connect like another app instance would, with full control over what is sent.
async fn raw_client(port: u16, app_version: &str, screen: Rect) -> (uuid::Uuid, String, impl AsyncRead + Unpin, impl AsyncWrite + Unpin) {
    let tmp = Tmp::new();
    let id = smk_core::tls::Identity::load_or_create(&tmp.0, false).unwrap();
    // Wait for the engine to listen.
    let tcp = loop {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Ok(t) => break t,
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    };
    let tls = smk_core::net::connector(id.client_config().unwrap())
        .connect("shared-mouse-keyboard".try_into().unwrap(), tcp)
        .await
        .unwrap();
    let node_id = uuid::Uuid::new_v4();
    let (rd, mut wr) = tokio::io::split(tls);
    let hello = Hello {
        protocol: PROTOCOL_VERSION,
        node_id,
        name: "raw".into(),
        os: Os::Linux,
        app_version: app_version.into(),
        port: 1,
        screen,
        layout: Layout::default(),
    };
    write_frame(&mut wr, &Message::Hello(hello)).await.unwrap();
    (node_id, id.fingerprint, rd, wr)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stranger_cannot_pair_without_the_user() {
    let tmp = Tmp::new();
    let screen = Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 };
    let (b, mut rb) = engine(&tmp, 25871, screen).await;
    let key = Message::Input(InputEvent::Key { code: 30, down: true });
    let (id, _, mut rd, mut wr) = raw_client(25871, "0.4.5", screen).await;
    tokio::spawn(async move { while smk_core::protocol::read_frame(&mut rd).await.is_ok() {} });

    // Before the user allows it, no code exists and none is accepted.
    write_frame(&mut wr, &Message::PairRequest).await.unwrap();
    for m in [Message::PairCode("123456".into()), Message::PairStart(vec![1; 33]), Message::PairConfirm { proof: [0; 32], layout: Layout::default() }] {
        write_frame(&mut wr, &m).await.unwrap();
    }
    write_frame(&mut wr, &key).await.unwrap();
    wait_until("asking", || matches!(pairing_of(&b, id), Some(UiPairing::Asking))).await;

    // Allowed, but the code is never typed: three guesses, then it's over.
    b.send(Command::AllowPair(id));
    wait_until("code shown", || showing_code(&b, id)).await;
    let Some(UiPairing::ShowCode { code }) = pairing_of(&b, id) else { unreachable!() };
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..3 {
        let (_, msg) = smk_core::pairing::start_initiator(wrong, "x", "y");
        write_frame(&mut wr, &Message::PairStart(msg)).await.unwrap();
        write_frame(&mut wr, &Message::PairConfirm { proof: [0; 32], layout: Layout::default() }).await.unwrap();
    }
    wait_until("pairing cancelled", || pairing_of(&b, id).is_none()).await;
    write_frame(&mut wr, &key).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(rb.try_recv().is_err(), "a stranger's key was injected");
    assert!(b.state().peers.iter().all(|p| !p.trusted));

    // Older versions prove nothing: not even asked about.
    let (old, _, _rd, mut wr) = raw_client(25871, "0.4.4", screen).await;
    write_frame(&mut wr, &Message::PairRequest).await.unwrap();
    wait_until("told to update", || matches!(pairing_of(&b, old), Some(UiPairing::Outdated))).await;
}

/// Forwards connections to `to` with a small delay, until `silent` is set:
/// then connections stay open but nothing gets through (power loss).
async fn proxy(port: u16, to: u16, silent: Arc<AtomicBool>) {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            let silent = silent.clone();
            tokio::spawn(async move {
                if silent.load(Ordering::SeqCst) {
                    return std::future::pending::<()>().await;
                }
                let s = loop {
                    match tokio::net::TcpStream::connect(("127.0.0.1", to)).await {
                        Ok(s) => break s,
                        Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
                    }
                };
                let ((cr, cw), (sr, sw)) = (c.into_split(), s.into_split());
                tokio::join!(pump(cr, sw, silent.clone()), pump(sr, cw, silent));
            });
        }
    });
}

async fn pump(mut r: impl AsyncRead + Unpin, mut w: impl AsyncWrite + Unpin, silent: Arc<AtomicBool>) {
    let mut buf = [0u8; 16384];
    while let Ok(n) = r.read(&mut buf).await {
        tokio::time::sleep(Duration::from_millis(5)).await;
        if n == 0 {
            return;
        }
        if silent.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if w.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn silent_machine_is_disconnected() {
    let tmp = Tmp::new();
    let silent = Arc::new(AtomicBool::new(false));
    proxy(25883, 25882, silent.clone()).await;
    let (a, _b, _rb, _, _) = paired_via(&tmp, 25881, 25882, 25883).await;
    a.simulate_input(CapturedEvent::Motion { x: 1279.0, y: 300.0, dx: 5.0, dy: 0.0 });
    wait_until("controlling B", || a.state().controlling.is_some()).await;
    // Idle but alive connections stay.
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(a.state().controlling.is_some());

    silent.store(true, Ordering::SeqCst);
    for _ in 0..140 {
        if a.state().controlling.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(a.state().controlling.is_none(), "the cursor came back");
    // (It may be connected again already, directly instead of via the proxy.)
    assert!(a.state().log.iter().any(|l| l.text.contains("stopped responding")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn third_machine_does_not_wipe_the_layout() {
    let tmp = Tmp::new();
    proxy(25894, 25893, Default::default()).await;
    let (a, b, _rb) = paired(&tmp, 25891, 25892).await;
    let (c, _rc) = engine(&tmp, 25893, Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 }).await;
    c.send(Command::SetName("gamma".into()));
    let ids = [&a, &b, &c].map(|h| h.state().me.node_id);
    b.send(Command::Connect("127.0.0.1:25894".into()));
    wait_until("connected", || peer(&b.state(), "gamma").is_some_and(|p| p.connected)).await;
    b.send(Command::Pair(ids[2]));
    allow(&c, ids[1]).await;
    wait_until("code", || showing_code(&c, ids[1])).await;
    let Some(UiPairing::ShowCode { code }) = pairing_of(&c, ids[1]) else { unreachable!() };
    b.send(Command::SubmitCode(ids[2], code));
    wait_until("same layout with all three everywhere", || {
        let l = [&a, &b, &c].map(|h| h.state().layout);
        l[0] == l[1] && l[1] == l[2] && ids.iter().all(|i| l[0].position(*i).is_some())
    })
    .await;
    // A and B are still next to each other the way they were.
    let l = a.state().layout;
    assert_eq!(l.neighbor(ids[0], Direction::Right), Some(ids[1]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unpairing_releases_held_keys_on_both_sides() {
    let tmp = Tmp::new();
    let (a, b, mut rb) = paired(&tmp, 25901, 25902).await;
    let (a_id, b_id) = (a.state().me.node_id, b.state().me.node_id);
    a.simulate_input(CapturedEvent::Motion { x: 1279.0, y: 300.0, dx: 5.0, dy: 0.0 });
    wait_until("controlling", || a.state().controlling.is_some()).await;
    a.simulate_input(CapturedEvent::Key { code: 30, down: true });
    while next_event(&mut rb).await != (InputEvent::Key { code: 30, down: true }) {}
    // B removes the machine controlling it.
    b.send(Command::Unpair(a_id));
    assert_eq!(next_event(&mut rb).await, InputEvent::Key { code: 30, down: false });
    wait_until("both unpaired", || {
        a.state().controlling.is_none() && b.state().controlled_by.is_none() && a.state().peers.iter().all(|p| !p.trusted)
    })
    .await;
    assert!(a.state().layout.position(b_id).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn machine_without_display_and_late_unpair_notice() {
    use smk_core::protocol::read_frame;
    let tmp = Tmp::new();
    let screen = Rect { x: 0.0, y: 0.0, w: 1280.0, h: 720.0 };
    let empty = Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 };
    let (a, _ra) = engine(&tmp, 25911, screen).await;
    let a_id = a.state().me.node_id;
    let (id, fp, mut rd, mut wr) = raw_client(25911, "0.4.5", screen).await;

    // Pair by hand, with the right code.
    write_frame(&mut wr, &Message::PairRequest).await.unwrap();
    allow(&a, id).await;
    wait_until("code", || showing_code(&a, id)).await;
    let Some(UiPairing::ShowCode { code }) = pairing_of(&a, id) else { unreachable!() };
    let (exchange, msg) = smk_core::pairing::start_initiator(&code, &fp, &a.state().me.fingerprint);
    write_frame(&mut wr, &Message::PairStart(msg)).await.unwrap();
    let reply = loop {
        if let Message::PairReply(m) = read_frame(&mut rd).await.unwrap() {
            break m;
        }
    };
    let key = exchange.finish(&reply).unwrap();
    write_frame(&mut wr, &Message::PairConfirm { proof: key.initiator_proof(), layout: Layout::default() }).await.unwrap();
    loop {
        if let Message::PairAccept { proof, .. } = read_frame(&mut rd).await.unwrap() {
            assert_eq!(proof, key.responder_proof());
            break;
        }
    }
    wait_until("in the layout", || a.state().layout.neighbor(a_id, Direction::Right) == Some(id)).await;
    let push = || a.simulate_input(CapturedEvent::Motion { x: 1279.0, y: 300.0, dx: 5.0, dy: 0.0 });
    let screen_seen = |want: Option<Rect>| {
        let a = a.clone();
        async move { wait_until("screen applied", || peer(&a.state(), "raw").is_some_and(|p| p.screen == want)).await }
    };

    // Its display goes away while the cursor is there: the cursor comes back
    // and stays here, until the display does.
    push();
    wait_until("controlling", || a.state().controlling.is_some()).await;
    write_frame(&mut wr, &Message::Screen(empty)).await.unwrap();
    screen_seen(None).await;
    wait_until("back", || a.state().controlling.is_none()).await;
    push();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(a.state().controlling.is_none());
    write_frame(&mut wr, &Message::Screen(screen)).await.unwrap();
    screen_seen(Some(screen)).await;
    push();
    wait_until("controlling again", || a.state().controlling.is_some()).await;

    // Unpaired, but this machine missed it and still acts as if paired:
    // it is told again.
    a.send(Command::Unpair(id));
    for _ in 0..2 {
        while !matches!(read_frame(&mut rd).await.unwrap(), Message::Unpaired) {}
        write_frame(&mut wr, &Message::Enter { x: 1.0, y: 1.0 }).await.unwrap();
    }
    assert!(a.state().controlled_by.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edge_resistance_works_both_ways_and_ignores_sliding() {
    let tmp = Tmp::new();
    let (a, _b, _rb) = paired(&tmp, 25921, 25922).await;
    let mut s = a.state().settings.clone();
    s.edge_resistance_px = 50.0;
    a.send(Command::SetSettings(s));
    wait_until("settings", || a.state().settings.edge_resistance_px == 50.0).await;
    let motion = |x: f64, dx: f64, dy: f64| a.simulate_input(CapturedEvent::Motion { x, y: 300.0, dx, dy });
    let settle = || tokio::time::sleep(Duration::from_millis(400));

    // Sliding along the edge, or a small bump, stays here.
    for _ in 0..20 {
        motion(1279.0, 1.0, 40.0);
    }
    settle().await;
    assert!(a.state().controlling.is_none());
    motion(1279.0, 40.0, 0.0);
    wait_until("pushed through", || a.state().controlling.is_some()).await;

    // Same on the way back.
    motion(f64::NAN, -30.0, 0.0);
    settle().await;
    assert!(a.state().controlling.is_some());
    motion(f64::NAN, -30.0, 0.0);
    wait_until("back", || a.state().controlling.is_none()).await;
}

fn text(s: &str) -> Clip {
    Clip::Data(ClipboardData { text: Some(s.into()), html: Some(format!("<b>{s}</b>")), ..Default::default() })
}

fn text_of(c: &FakeClipboard) -> Option<String> {
    match c.content() {
        Clip::Data(d) => d.text,
        _ => None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_copy_is_shared_and_never_echoed() {
    let tmp = Tmp::new();
    let (_a, _b, _rb, ca, cb) = paired_via(&tmp, 25931, 25932, 25932).await;
    ca.copy(text("one"));
    wait_until("B has it", || text_of(&cb).as_deref() == Some("one")).await;
    // Copied on B right after receiving: must still reach A.
    cb.copy(text("two"));
    wait_until("A has it", || text_of(&ca).as_deref() == Some("two")).await;
    // It must not bounce back (each write by the app adds a "<meta>").
    tokio::time::sleep(Duration::from_millis(1500)).await;
    for (c, want) in [(&ca, "<meta><b>two</b>"), (&cb, "<b>two</b>")] {
        let Clip::Data(d) = c.content() else { panic!() };
        assert_eq!(d.html.as_deref(), Some(want));
    }

    // Images of the same size are told apart.
    for fill in [1u8, 2] {
        ca.copy(Clip::Data(ClipboardData { image_png: Some(vec![fill; 100]), ..Default::default() }));
        wait_until("image", || matches!(cb.content(), Clip::Data(d) if d.image_png == Some(vec![fill; 100]))).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn newer_local_copy_replaces_files_waiting_for_a_paste() {
    use smk_core::engine::TransferState;
    let tmp = Tmp::new();
    let (a, b, _rb, ca, cb) = paired_via(&tmp, 25941, 25942, 25942).await;
    let f = tmp.join("old.txt");
    std::fs::write(&f, "old").unwrap();
    let pending = || transfer_on(&b.state(), true).is_some_and(|t| t.state == TransferState::Pending);

    cb.copy(text("same"));
    wait_until("shared", || text_of(&ca).as_deref() == Some("same")).await;
    // The same text as before, and something the app can't read.
    for newer in [text("same"), Clip::Data(ClipboardData::default())] {
        a.send(Command::OfferFiles(vec![f.clone()]));
        wait_until("offered", pending).await;
        // What macOS shares by itself isn't a copy made on B.
        cb.copy(Clip::Universal);
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(pending());
        cb.copy(newer);
        wait_until("offer dropped", || !pending()).await;
    }
}
