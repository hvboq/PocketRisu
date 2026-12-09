use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use axum::{body::Body, extract::State, routing::post, Router};
use bytes::Bytes;
use futures_util::{future::join_all, stream};
use pocketrisu_server::chat_fingerprint::{chat_metadata_fingerprint, message_fingerprints, prefix_fingerprint};
use pocketrisu_server::chat_store::{
    compute_buffer_etag, compute_chat_content_hash, compute_legacy_full_chat_hash,
    unlisted_chat_body_key, DELETED_CHAT_IDS_KEY, UNLISTED_CHAT_POSTS_KEY,
};
use pocketrisu_server::cold_storage::{encode_cold_storage_canonical_buffer, COLD_STORAGE_HEADER};
use pocketrisu_server::db::DB_BLOB_KEY;
use pocketrisu_server::hash::calculate_hash_hex;
use pocketrisu_server::risu_save::{decode_risu_save, encode_risu_save_legacy, normalize_json, MAGIC_HEADER};
use pocketrisu_server::{build_router, AppState};
use reqwest::{Client, RequestBuilder, StatusCode};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};

const JOBS: &str = "/api/model-jobs";
const PENDING: &str = "/api/pending-sends";

// An upstream request can be held before headers, then advanced by exact SSE frames.
struct Lane {
    name: String,
    headers: oneshot::Sender<()>,
    frames: mpsc::Sender<Bytes>,
}

async fn upstream(
    State(arrivals): State<mpsc::Sender<Lane>>,
    name: String,
) -> impl axum::response::IntoResponse {
    let (headers, release) = oneshot::channel();
    let (frames, rx) = mpsc::channel::<Bytes>(4);
    arrivals
        .send(Lane {
            name,
            headers,
            frames,
        })
        .await
        .unwrap();
    let _ = release.await;
    let body = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|b| (Ok::<_, std::io::Error>(b), rx))
    });
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(body),
    )
}

async fn serve(app: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (url, task)
}

#[derive(Clone)]
struct Api {
    client: Client,
    base: String,
    token: String,
    target: String,
}

async fn json_response(request: RequestBuilder, status: u16) -> Value {
    let r = request.send().await.unwrap();
    let url = r.url().clone();
    let actual = r.status().as_u16();
    let body = r.text().await.unwrap();
    assert_eq!(actual, status, "{url}: {body}");
    serde_json::from_str(&body).unwrap()
}

impl Api {
    fn get(&self, path: &str) -> RequestBuilder {
        self.client
            .get(format!("{}{path}", self.base))
            .header("risu-auth", &self.token)
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.client
            .post(format!("{}{path}", self.base))
            .header("risu-auth", &self.token)
            .header("x-session-id", "test")
    }

    fn create(
        &self,
        chat: &str,
        generation: &str,
        owner: Option<&str>,
        kind: &str,
    ) -> RequestBuilder {
        self.post(JOBS).json(&json!({
            "chatId":chat, "ownerCharId":owner, "generationId":generation, "kind":kind,
            "streaming":true, "model":format!("model-{chat}"), "modelLabel":chat,
            "inputTokens":10, "outputTokens":20, "maxContext":1000, "method":"POST",
            "targetUrl":self.target, "body":generation,
        }))
    }

    async fn start(&self, chat: &str, generation: &str, owner: Option<&str>, kind: &str) -> String {
        json_response(self.create(chat, generation, owner, kind), 200).await["jobId"]
            .as_str()
            .unwrap()
            .into()
    }

    async fn job(&self, id: &str) -> Value {
        json_response(self.get(&format!("{JOBS}/{id}")), 200).await
    }

    async fn until(&self, id: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        for _ in 0..1000 {
            let row = self.job(id).await;
            if predicate(&row) {
                return row;
            }
            sleep(Duration::from_millis(3)).await;
        }
        panic!("timed out waiting for {id}: {}", self.job(id).await);
    }

    async fn snapshot(&self) -> Value {
        json_response(self.get(&format!("{JOBS}?snapshot=1")), 200).await
    }

    async fn claim(&self, id: &str) {
        assert_eq!(
            json_response(self.post(&format!("{JOBS}/{id}/claim")), 200).await["success"],
            true
        );
    }

    async fn cancel(&self, id: &str) -> Value {
        json_response(self.post(&format!("{JOBS}/{id}/cancel")), 200).await
    }

    async fn reader(&self, id: &str) -> reqwest::Response {
        let r = self
            .get(&format!("{JOBS}/{id}/stream"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["x-model-job-id"], id);
        r
    }
}

struct Harness {
    api: Api,
    state: Arc<AppState>,
    arrivals: mpsc::Receiver<Lane>,
    servers: [JoinHandle<()>; 2],
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.servers {
            task.abort();
        }
    }
}

impl Harness {
    async fn new(root: &Path) -> Self {
        let state = AppState::init(root.to_path_buf(), None, 0).unwrap();
        let (base, app) = serve(build_router(state.clone())).await;
        let (tx, arrivals) = mpsc::channel(16);
        let (target, relay) = serve(Router::new().route("/", post(upstream)).with_state(tx)).await;
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap();
        let password = json!({"password":"job-test"});
        let _ = client
            .post(format!("{base}/api/set_password"))
            .json(&password)
            .send()
            .await
            .unwrap();
        let login = json_response(
            client.post(format!("{base}/api/login")).json(&password),
            200,
        )
        .await;
        let token = login["token"].as_str().unwrap().to_owned();
        let api = Api {
            client,
            base,
            token,
            target,
        };
        Self {
            api,
            state,
            arrivals,
            servers: [app, relay],
        }
    }

    fn db(&self) -> Connection {
        Connection::open_with_flags(
            self.state.save_dir.join("model-jobs.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    async fn lanes(&mut self, count: usize) -> HashMap<String, Lane> {
        let mut incoming = HashMap::new();
        for _ in 0..count {
            let lane = self.arrivals.recv().await.unwrap();
            assert!(incoming.insert(lane.name.clone(), lane).is_none());
        }
        incoming
    }
}

// Own the runtime so all HTTP, timer and SQLite handles close before Windows temp cleanup.
fn exercise<F: Future<Output = ()>>(test: impl FnOnce(Harness) -> F) {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).expect("remove isolated test database");
        }
    }
    let root = Temp(std::env::temp_dir().join(format!("pocketrisu-jobs-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        timeout(Duration::from_secs(45), async {
            test(Harness::new(&root.0).await).await
        })
        .await
        .expect("HTTP scenario timed out");
    });
}

fn id_set(list: &Value) -> HashSet<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|job| job["id"].as_str().unwrap())
        .collect()
}

#[test]
fn four_main_jobs_stream_poll_claim() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let (a, b, c, d) = tokio::join!(
            api.start("A", "gen-A", Some("char-A"), "main"),
            api.start("B", "gen-B", Some("char-B"), "main"),
            api.start("C", "gen-C", Some("char-C"), "main"),
            api.start("D", "gen-D", Some("char-D"), "main"),
        );
        let ids = [a, b, c, d];
        let chats = ["A", "B", "C", "D"];
        let mut lanes = h.lanes(4).await;
        let mut writers = Vec::new();
        let mut readers = Vec::new();
        let mut pollers = Vec::new();
        let mut received = Vec::new();
        let mut expected: [Vec<u8>; 4] = Default::default();
        let active = json_response(api.get(&format!("{JOBS}?active=1")), 200).await;
        assert_eq!(
            id_set(&active["jobs"]),
            ids.iter().map(String::as_str).collect()
        );
        assert_eq!(active["jobs"].as_array().unwrap().len(), 4);
        assert!(id_set(&api.snapshot().await["unclaimed"]).is_empty());
        for (i, chat) in chats.iter().enumerate() {
            let lane = lanes.remove(&format!("gen-{chat}")).unwrap();
            json_response(api.post(&format!("{JOBS}/{}/claim", ids[i])), 409).await;
            lane.headers.send(()).unwrap();
            writers.push(Some(lane.frames));
            let mut r = api.reader(&ids[i]).await;
            assert_eq!(r.headers()["content-type"], "text/event-stream");
            assert_eq!(r.headers()["x-model-job-status"], "running");
            let (progress, seen) = tokio::sync::watch::channel(0usize);
            received.push(seen);
            readers.push(tokio::spawn(async move {
                let mut body = Vec::new();
                while let Some(chunk) = r.chunk().await.unwrap() {
                    body.extend_from_slice(&chunk);
                    progress.send_replace(body.len());
                }
                body
            }));
            let api = api.clone();
            let id = ids[i].clone();
            let chat = chats[i];
            pollers.push(tokio::spawn(async move {
                let mut last_bytes = 0;
                loop {
                    let row = api.job(&id).await;
                    assert_eq!(row["chatId"], chat);
                    assert_eq!(row["generationId"], format!("gen-{chat}"));
                    assert_eq!(row["ownerCharId"], format!("char-{chat}"));
                    assert_eq!(row["model"], format!("model-{chat}"));
                    let bytes = row["bytes"].as_u64().unwrap();
                    assert!(bytes >= last_bytes, "{row}");
                    last_bytes = bytes;
                    if row["status"] == "done" {
                        return;
                    }
                    assert_eq!(row["status"], "running");
                    sleep(Duration::from_millis(2)).await;
                }
            }));
        }
        for round in 0..32 {
            let mut frames = Vec::new();
            for i in 0..4 {
                let n = [1, 127, 4097, 65_537][(i + round) % 4];
                let frame = Bytes::from(format!(
                    "data: {}-{round}-\u{03bb}{}\n\n",
                    chats[i],
                    chats[i].repeat(n)
                ));
                expected[i].extend_from_slice(&frame);
                frames.push(writers[i].as_ref().unwrap().send(frame));
            }
            for send in join_all(frames).await {
                send.unwrap();
            }
            if round % 8 == 0 {
                for (seen, prefix) in received.iter_mut().zip(expected.iter()) {
                    seen.wait_for(|n| *n == prefix.len()).await.unwrap();
                }
                join_all((0..4).map(|i| {
                    let len = expected[i].len();
                    api.until(&ids[i], move |r| r["bytes"] == len)
                }))
                .await;
            }
        }
        let mut finished = HashSet::new();
        for i in [3, 1, 2, 0] {
            drop(writers[i].take());
            let row = api.until(&ids[i], |r| r["status"] == "done").await;
            assert_eq!(row["upstreamStatus"], 200);
            assert_eq!(row["bytes"], expected[i].len());
            assert!(row["endedAt"].as_i64().unwrap() >= row["createdAt"].as_i64().unwrap());
            finished.insert(i);
            let snap = api.snapshot().await;
            assert!(id_set(&snap["unclaimed"]).contains(ids[i].as_str()));
            assert_eq!(
                id_set(&snap["active"]),
                (0..4)
                    .filter(|j| !finished.contains(j))
                    .map(|j| ids[j].as_str())
                    .collect()
            );
            if i == 3 {
                let extra = Bytes::from_static(b"data: A-final\n\n");
                expected[0].extend_from_slice(&extra);
                let (_, send) =
                    tokio::join!(api.claim(&ids[i]), writers[0].as_ref().unwrap().send(extra));
                send.unwrap();
            }
        }
        tokio::join!(api.claim(&ids[0]), api.claim(&ids[1]), api.claim(&ids[2]));
        let db = h.db();
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM model_jobs", [], |r| r
                .get::<_, usize>(0))
                .unwrap(),
            4
        );
        for (i, (reader, poller)) in readers.into_iter().zip(pollers).enumerate() {
            poller.await.unwrap();
            assert_eq!(&reader.await.unwrap()[..], &expected[i], "live lane {i}");
            let replay = api.reader(&ids[i]).await.bytes().await.unwrap();
            assert_eq!(&replay[..], &expected[i], "offset-zero lane {i}");
            assert_eq!(
                fs::read(h.state.model_jobs.journal_path(&ids[i])).unwrap(),
                expected[i]
            );
            let tuple = db.query_row("SELECT chat_id, char_id, generation_id, status, bytes, claimed FROM model_jobs WHERE id = ?",
                [&ids[i]],|r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,usize>(4)?,r.get::<_,bool>(5)?))).unwrap();
            assert_eq!(
                tuple,
                (
                    chats[i].into(),
                    format!("char-{}", chats[i]),
                    format!("gen-{}", chats[i]),
                    "done".into(),
                    expected[i].len(),
                    true
                )
            );
        }
        assert_eq!(api.snapshot().await, json!({"active":[],"unclaimed":[]}));
    });
}

#[test]
fn single_main_per_chat_and_owner_char_and_aux_independence() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let attempts = join_all((0..4).map(|i| {
            api.create("A", &format!("try-{i}"), Some("char-A"), "main")
                .send()
        }))
        .await;
        let mut winner = None;
        let mut conflicts = Vec::new();
        for (i, attempt) in attempts.into_iter().enumerate() {
            let r = attempt.unwrap();
            let code = r.status().as_u16();
            let row = r.json::<Value>().await.unwrap();
            match code {
                200 => assert!(winner
                    .replace((
                        row["jobId"].as_str().unwrap().to_owned(),
                        format!("try-{i}")
                    ))
                    .is_none()),
                409 => conflicts.push(row),
                _ => panic!("unexpected {code}: {row}"),
            }
        }
        let (id, generation) = winner.unwrap();
        assert_eq!(conflicts.len(), 3);
        let same_owner = json_response(
            api.create("A-sibling", "other", Some("char-A"), "main"),
            409,
        )
        .await;
        conflicts.push(same_owner);
        for r in conflicts {
            assert_eq!(r["jobId"], id);
            assert_eq!(r["generationId"], generation);
            assert_eq!(r["chatId"], "A");
        }
        let (peer, aux) = tokio::join!(
            api.start("B", "peer", Some("char-B"), "main"),
            api.start("A", "aux", Some("char-A"), "aux"),
        );
        let lanes = h.lanes(3).await;
        assert_eq!(
            lanes.keys().map(String::as_str).collect::<HashSet<_>>(),
            HashSet::from([generation.as_str(), "peer", "aux"])
        );
        assert_eq!(
            id_set(&api.snapshot().await["active"]),
            HashSet::from([id.as_str(), peer.as_str()])
        );
        assert_eq!(api.job(&aux).await["kind"], "aux");
        // Per-chat fallback also protects earlier clients that omit the owner.
        json_response(api.create("B", "legacy", None, "main"), 409).await;
        for (chat, g) in [("A", "old"), ("A", "new"), ("B", "peer")] {
            json_response(
                api.post(PENDING)
                    .json(&json!({"chatId":chat,"generationId":g})),
                200,
            )
            .await;
        }
        let delete = |query: &str| {
            api.client
                .delete(format!("{}{PENDING}/A{query}", api.base))
                .header("risu-auth", &api.token)
        };
        json_response(delete("?generationId=old"), 200).await;
        let claim = |g: &str| {
            api.post(&format!("{PENDING}/A/claim"))
                .json(&json!({"generationId":g}))
        };
        assert_eq!(json_response(claim("old"), 200).await["claimed"], false);
        assert_eq!(
            json_response(
                api.post(&format!("{PENDING}/A/claim?generationId=old")),
                200
            )
            .await["claimed"],
            false
        );
        json_response(
            api.post(&format!("{PENDING}/A/claim?generationId=old"))
                .json(&json!({"generationId":"new"})),
            400,
        )
        .await;
        let claims = join_all((0..4).map(|_| json_response(claim("new"), 200))).await;
        assert_eq!(claims.iter().filter(|r| r["claimed"] == true).count(), 1);
        assert_eq!(
            json_response(api.get(PENDING), 200).await["pendingSends"][0]["chatId"],
            "B"
        );
        for query in ["?generationId=new", ""] {
            json_response(
                api.post(PENDING)
                    .json(&json!({"chatId":"A","generationId":"new"})),
                200,
            )
            .await;
            json_response(delete(query), 200).await;
            assert_eq!(json_response(claim("new"), 200).await["claimed"], false);
        }
        assert_eq!(
            json_response(api.post(&format!("{PENDING}/B/claim")), 200).await["claimed"],
            true
        );
        for (_, lane) in lanes {
            lane.headers.send(()).unwrap();
            lane.frames.send(Bytes::from(lane.name)).await.unwrap();
        }
        assert_eq!(api.reader(&aux).await.bytes().await.unwrap(), "aux");
        api.until(&peer, |r| r["status"] == "done").await;
        api.until(&id, |r| r["status"] == "done").await;
        assert_eq!(
            id_set(&api.snapshot().await["unclaimed"]),
            HashSet::from([id.as_str(), peer.as_str()])
        );
    });
}

#[test]
fn cancel_preserves_terminal_journal_and_aborts_live_lane() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let (held, mid, peer) = tokio::join!(
            api.start("A", "held", Some("owner"), "main"),
            api.start("B", "mid", None, "main"),
            api.start("C", "peer", None, "main"),
        );
        let mut lanes = h.lanes(3).await;
        let mut pre = lanes.remove("held").unwrap();
        let partial = lanes.remove("mid").unwrap();
        partial.headers.send(()).unwrap();
        let finish = lanes.remove("peer").unwrap();
        finish.headers.send(()).unwrap();
        partial
            .frames
            .send(Bytes::from_static(b"partial\n"))
            .await
            .unwrap();
        finish
            .frames
            .send(Bytes::from_static(b"peer-first\n"))
            .await
            .unwrap();
        let pre_reader = {
            let api = api.clone();
            let id = held.clone();
            tokio::spawn(async move { api.reader(&id).await.bytes().await.unwrap() })
        };
        api.until(&mid, |r| r["bytes"] == 8).await;
        let reader = api.reader(&mid).await;
        let auth = api
            .client
            .post(format!("{}{JOBS}/{peer}/cancel", api.base))
            .send()
            .await
            .unwrap();
        assert!(auth.status().is_client_error());
        let (one, two) = tokio::join!(api.cancel(&held), api.cancel(&held));
        assert_eq!(one["status"], "aborted");
        assert_eq!(two["status"], "aborted");
        assert_ne!(one["aborted"], two["aborted"]);
        // The upstream handler never returns headers. The relay must close its socket.
        timeout(Duration::from_secs(3), pre.headers.closed())
            .await
            .expect("upstream still waiting for headers");
        assert!(pre_reader.await.unwrap().is_empty());
        assert_eq!(
            api.cancel(&mid).await,
            json!({"success":true,"aborted":true,"status":"aborted"})
        );
        assert_eq!(reader.bytes().await.unwrap(), "partial\n");
        timeout(Duration::from_secs(3), partial.frames.closed())
            .await
            .expect("upstream still producing");
        assert_eq!(api.job(&mid).await["bytes"], 8);
        let replacement = api.start("A", "reuse", Some("owner"), "main").await;
        let reused = h.arrivals.recv().await.unwrap();
        reused.headers.send(()).unwrap();
        reused
            .frames
            .send(Bytes::from_static(b"reused"))
            .await
            .unwrap();
        drop(reused.frames);
        finish
            .frames
            .send(Bytes::from_static(b"peer-last\n"))
            .await
            .unwrap();
        drop(finish.frames);
        assert_eq!(
            api.reader(&replacement).await.bytes().await.unwrap(),
            "reused"
        );
        let done = api.until(&peer, |r| r["status"] == "done").await;
        let journal = h.state.model_jobs.journal_path(&peer);
        assert_eq!(fs::read(&journal).unwrap(), b"peer-first\npeer-last\n");
        assert_eq!(
            api.cancel(&peer).await,
            json!({"success":true,"aborted":false,"status":"done"})
        );
        assert_eq!(api.job(&peer).await, done);
        assert_eq!(
            api.reader(&peer).await.bytes().await.unwrap(),
            "peer-first\npeer-last\n"
        );
        assert_eq!(fs::read(&journal).unwrap(), b"peer-first\npeer-last\n");
        assert_eq!(
            id_set(&api.snapshot().await["unclaimed"]),
            HashSet::from([peer.as_str(), replacement.as_str()])
        );
        let failed = json_response(
            api.post(JOBS).json(&json!({
                "chatId":"timeout", "targetUrl":api.target, "body":"timeout", "timeoutMs":150
            })),
            200,
        )
        .await;
        let failed = failed["jobId"].as_str().unwrap();
        let before = api.until(failed, |r| r["status"] == "failed").await;
        assert_eq!(
            api.cancel(failed).await,
            json!({"success":true,"status":"failed","aborted":false})
        );
        assert_eq!(api.job(failed).await, before);
        assert!(h.state.model_jobs.journal_path(failed).is_file());
        assert_eq!(
            json_response(api.post(&format!("{JOBS}/missing/cancel")), 404).await["error"],
            "Job not found"
        );
    });
}

#[test]
fn snapshot_returns_atomic_active_and_unclaimed() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let ids = join_all((0..12).map(|i| {
            let api = api.clone();
            async move {
                let key = format!("chat-{i}");
                api.start(&key, &key, None, "main").await
            }
        }))
        .await;
        let lanes = h.lanes(ids.len()).await;
        assert_eq!(id_set(&api.snapshot().await["active"]).len(), ids.len());
        let names: HashSet<_> = ids.iter().map(String::as_str).collect();
        let (advance, mut gate) = oneshot::channel();
        let mut advance = Some(advance);
        let complete = tokio::spawn(async move {
            for (i, (_, lane)) in lanes.into_iter().enumerate() {
                if i == 1 {
                    (&mut gate).await.unwrap();
                }
                lane.headers.send(()).unwrap();
                lane.frames.send(Bytes::from(lane.name)).await.unwrap();
                drop(lane.frames);
                sleep(Duration::from_millis(3)).await;
            }
        });
        let mut mixed = false;
        loop {
            let snapshot = api.snapshot().await;
            let active = id_set(&snapshot["active"]);
            let terminal = id_set(&snapshot["unclaimed"]);
            assert!(active.is_disjoint(&terminal));
            assert_eq!(
                active.union(&terminal).copied().collect::<HashSet<_>>(),
                names
            );
            if !active.is_empty() && !terminal.is_empty() {
                mixed = true;
                if let Some(advance) = advance.take() {
                    advance.send(()).unwrap();
                }
            }
            if active.is_empty() {
                break;
            }
        }
        complete.await.unwrap();
        assert!(mixed);
    });
}

#[test]
fn journal_create_failure_releases_admission() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let directory = h.state.save_dir.join("model-jobs");
        fs::remove_dir(&directory).unwrap();
        fs::write(&directory, b"not a directory").unwrap();
        let result = json_response(api.create("A", "failed", Some("char-A"), "main"), 500).await;
        assert!(result["error"].as_str().unwrap().contains("journal"));
        assert_eq!(
            h.db()
                .query_row("SELECT COUNT(*) FROM model_jobs", [], |r| r
                    .get::<_, u32>(0))
                .unwrap(),
            0
        );
        assert_eq!(api.snapshot().await, json!({"active":[],"unclaimed":[]}));
        fs::remove_file(&directory).unwrap();
        fs::create_dir(&directory).unwrap();
        let id = api.start("A", "retry", Some("char-A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        assert_eq!(lane.name, "retry");
        lane.headers.send(()).unwrap();
        lane.frames
            .send(Bytes::from_static(b"after-retry"))
            .await
            .unwrap();
        drop(lane.frames);
        assert_eq!(api.reader(&id).await.bytes().await.unwrap(), "after-retry");
        assert_eq!(api.job(&id).await["status"], "done");
    });
}

#[test]
fn external_writer_contention_preserves_jobs() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let path = h.state.save_dir.join("model-jobs.db");
        let (held, ready) = oneshot::channel();
        // This independent OS thread can release the lock even if all Tokio workers await SQLite.
        let external = std::thread::spawn(move || {
            let db = Connection::open(path).unwrap();
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            held.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            db.execute_batch("COMMIT").unwrap();
        });
        ready.await.unwrap();
        let (a, b, c, marker) = tokio::join!(
            api.start("A", "a", None, "main"),
            api.start("B", "b", None, "main"),
            api.start("C", "c", None, "main"),
            json_response(
                api.post(PENDING)
                    .json(&json!({"chatId":"pending","generationId":"x"})),
                200
            )
        );
        external.join().unwrap();
        assert_eq!(marker["success"], true);
        for (_, lane) in h.lanes(3).await {
            lane.headers.send(()).unwrap();
            lane.frames.send(Bytes::from(lane.name)).await.unwrap();
        }
        for (id, expected) in [(a, "a"), (b, "b"), (c, "c")] {
            assert_eq!(api.reader(&id).await.bytes().await.unwrap(), expected);
            api.claim(&id).await;
        }
        let db = h.db();
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM model_jobs WHERE status='done' AND bytes=1 AND claimed=1",
                [],
                |r| r.get::<_, usize>(0)
            )
            .unwrap(),
            3
        );
        assert_eq!(
            db.query_row(
                "SELECT generation_id FROM pending_sends WHERE chat_id='pending'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "x"
        );
        assert_eq!(
            db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
    });
}

#[test]
fn queued_read_flush_preserves_concurrent_chat_save() {
    exercise(|h| async move {
        let api = &h.api;
        let r = api.post("/api/session").send().await.unwrap();
        assert_eq!(r.status(), 200);
        let cookie = r.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a","old-a")]},
                                         {"chaId":"B","name":"B","chats":[chat("b","old-b")]}]});
        let path = hex::encode(DB_BLOB_KEY);
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        let read = || api.get("/api/read").header("file-path", &path);
        read().send().await.unwrap().error_for_status().unwrap();
        let save = |owner: &str, id: &str, data: &str| {
            api.post(&format!("/api/chat-content/{owner}/0"))
                .header("x-chat-id", id)
                .json(&chat(id, data))
        };
        json_response(save("A", "a", "updated-a"), 200).await;
        // Stop the read exactly at flush entry. It must already own the write queue at this point.
        let gate = h.state.flush_lock.lock().await;
        let request = read();
        let reading = tokio::spawn(async move { request.send().await.unwrap() });
        timeout(Duration::from_secs(2), async {
            while h.state.storage_queue.try_lock().is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("read attempted to flush outside the storage queue");
        let request = save("B", "b", "acknowledged-b");
        let saving = tokio::spawn(async move { json_response(request, 200).await });
        drop(gate);
        let (read, saved) = tokio::join!(reading, saving);
        let response = read.unwrap();
        let etag = response.headers()["x-db-etag"].to_str().unwrap().to_owned();
        assert_eq!(compute_buffer_etag(&response.bytes().await.unwrap()), etag);
        assert_eq!(saved.unwrap()["success"], true);
        let live = api
            .get("/api/chat-content/B/0")
            .header("x-chat-id", "b")
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(
            decode_risu_save(&live).unwrap()["message"][0]["data"],
            "acknowledged-b"
        );
        json_response(api.post("/api/db/flush").header("cookie", cookie), 200).await;
        let persisted = h
            .state
            .db
            .lock()
            .unwrap()
            .kv_get(DB_BLOB_KEY)
            .unwrap()
            .unwrap();
        let full = decode_risu_save(&persisted).unwrap();
        assert_eq!(
            full["characters"][0]["chats"][0]["message"][0]["data"],
            "updated-a"
        );
        assert_eq!(
            full["characters"][1]["chats"][0]["message"][0]["data"],
            "acknowledged-b"
        );

        // Cold chat hydration also rebuilds the store and must wait behind a queued writer.
        let guard = h.state.storage_queue.lock().await;
        pocketrisu_server::chat_store::invalidate_db_cache(&h.state);
        let cold = api.get("/api/chat-content/B/0").header("x-chat-id", "b");
        let mut loading =
            tokio::spawn(async move { cold.send().await.unwrap().bytes().await.unwrap() });
        assert!(timeout(Duration::from_millis(50), &mut loading)
            .await
            .is_err());
        assert!(h.state.cache.lock().unwrap().full_chat_store.is_none());
        drop(guard);
        assert_eq!(
            decode_risu_save(&loading.await.unwrap()).unwrap()["message"][0]["data"],
            "acknowledged-b"
        );
    });
}

#[test]
fn sqlite_failures_surface_and_failed_finalization_retries() {
    exercise(|mut h| async move {
        let api = &h.api;
        let db = Connection::open(h.state.save_dir.join("model-jobs.db")).unwrap();
        let id = api.start("A", "gen", None, "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        let url = format!("{JOBS}/{id}");
        db.execute(
            "UPDATE model_jobs SET input_tokens='invalid integer' WHERE id = ?",
            [&id],
        )
        .unwrap();
        json_response(api.get(&url), 500).await;
        json_response(api.get(&format!("{JOBS}?active=1")), 500).await;
        json_response(api.get(&format!("{JOBS}?snapshot=1")), 500).await;
        db.execute(
            "UPDATE model_jobs SET input_tokens=NULL WHERE id = ?",
            [&id],
        )
        .unwrap();

        db.execute_batch(
            "CREATE TRIGGER reject_done BEFORE UPDATE OF status ON model_jobs
            WHEN NEW.status = 'done' BEGIN SELECT RAISE(ABORT,'terminal write rejected'); END",
        )
        .unwrap();
        lane.headers.send(()).unwrap();
        lane.frames
            .send(Bytes::from_static(b"durable reply"))
            .await
            .unwrap();
        drop(lane.frames);
        timeout(Duration::from_secs(3), async {
            loop {
                let r = api.get(&url).send().await.unwrap();
                if r.status() == 500 {
                    assert!(r.text().await.unwrap().contains("terminal write rejected"));
                    break;
                }
                assert_eq!(r.status(), 200);
                sleep(Duration::from_millis(3)).await;
            }
        })
        .await
        .unwrap();
        json_response(api.post(&format!("{url}/claim")), 500).await;
        db.execute_batch("DROP TRIGGER reject_done").unwrap();
        timeout(Duration::from_secs(4), async {
            while db
                .query_row("SELECT status FROM model_jobs WHERE id = ?", [&id], |r| {
                    r.get::<_, String>(0)
                })
                .unwrap()
                != "done"
            {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("terminal row never reconciled");
        assert_eq!(api.job(&id).await["bytes"], 13);
        assert_eq!(
            api.reader(&id).await.bytes().await.unwrap(),
            "durable reply"
        );

        db.execute_batch(
            "CREATE TRIGGER reject_claim BEFORE UPDATE OF claimed ON model_jobs
            BEGIN SELECT RAISE(ABORT,'claim write rejected'); END",
        )
        .unwrap();
        json_response(api.post(&format!("{url}/claim")), 500).await;
        assert_eq!(api.job(&id).await["claimed"], false);

        db.execute_batch("DROP TABLE pending_sends").unwrap();
        json_response(api.get(PENDING), 500).await;
        json_response(api.post(PENDING).json(&json!({"chatId":"A"})), 500).await;
        json_response(api.post(&format!("{PENDING}/A/claim")), 500).await;
        json_response(
            api.client
                .delete(format!("{}{PENDING}/A", api.base))
                .header("risu-auth", &api.token),
            500,
        )
        .await;
    });
}

#[test]
fn claim_flushes_cold_chat_and_preserves_retry_on_sqlite_failure() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a","stale")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        // Keep db_cache cold while caching an acknowledged chat write in full_chat_store.
        pocketrisu_server::chat_store::invalidate_db_cache(&h.state);
        json_response(
            api.post("/api/chat-content/A/0")
                .header("x-chat-id", "a")
                .json(&chat("a", "cold-ack")),
            200,
        )
        .await;

        let job_id = api.start("a", "gen-claim", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"done")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        {
            let db_lock = h.state.db.lock().unwrap();
            db_lock
                .conn()
                .execute_batch(
                    "CREATE TRIGGER fail_db_ins BEFORE INSERT ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'disk full'); END;
                     CREATE TRIGGER fail_db_upd BEFORE UPDATE ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }

        // Failed cold flush aborts the claim, preserves retry timer, and blocks cold rebuild.
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 500).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);
        assert!(h
            .state
            .cache
            .lock()
            .unwrap()
            .save_timer_gens
            .contains_key(&pocketrisu_server::chat_store::db_hex_key()));
        let read_err = api.get("/api/read").header("file-path", &path).send().await.unwrap();
        assert_eq!(read_err.status(), StatusCode::INTERNAL_SERVER_ERROR);

        {
            let db_lock = h.state.db.lock().unwrap();
            db_lock
                .conn()
                .execute_batch("DROP TRIGGER fail_db_ins; DROP TRIGGER fail_db_upd;")
                .unwrap();
        }

        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
        let persisted = h
            .state
            .db
            .lock()
            .unwrap()
            .kv_get(DB_BLOB_KEY)
            .unwrap()
            .unwrap();
        let full = decode_risu_save(&persisted).unwrap();
        assert_eq!(
            full["characters"][0]["chats"][0]["message"][0]["data"],
            "cold-ack"
        );
    });
}

#[test]
fn generation_lookup_and_cancel_cover_main_and_aux_preserving_terminal() {
    exercise(|mut h| async move {
        let api = &h.api;
        let main_id = api.start("chat-m", "gen-main", Some("char-m"), "main").await;
        let main_lane = h.arrivals.recv().await.unwrap();
        main_lane.headers.send(()).unwrap();
        main_lane
            .frames
            .send(Bytes::from_static(b"kept"))
            .await
            .unwrap();
        drop(main_lane.frames);
        api.until(&main_id, |j| j["status"] == "done").await;

        let aux_id = api.start("aux-1", "gen-aux", Some("char-a"), "aux").await;
        let _aux_lane = h.arrivals.recv().await.unwrap();

        let snap = api.snapshot().await;
        assert!(snap["active"].as_array().unwrap().is_empty());
        assert_eq!(snap["unclaimed"].as_array().unwrap().len(), 1);

        let found_aux = json_response(
            api.get(&format!("{JOBS}?generationId=gen-aux&chatId=aux-1")),
            200,
        )
        .await;
        assert_eq!(found_aux["jobs"][0]["id"], aux_id);
        assert_eq!(found_aux["jobs"][0]["kind"], "aux");

        let found_main = json_response(
            api.get(&format!("{JOBS}?generationId=gen-main&chatId=chat-m")),
            200,
        )
        .await;
        assert_eq!(found_main["jobs"][0]["id"], main_id);
        assert_eq!(found_main["jobs"][0]["status"], "done");

        let cancel_aux = json_response(
            api.post(&format!("{JOBS}/cancel")).json(&json!({
                "generationId": "gen-aux",
                "chatId": "aux-1",
                "ownerCharId": "char-a"
            })),
            200,
        )
        .await;
        assert_eq!(cancel_aux["aborted"], 1);
        assert_eq!(cancel_aux["abortedIds"][0], aux_id);
        assert_eq!(api.job(&aux_id).await["status"], "aborted");

        // Cancelling a terminal generation is a no-op and preserves its journal.
        let cancel_done = json_response(
            api.post(&format!("{JOBS}/cancel")).json(&json!({
                "generationId": "gen-main",
                "chatId": "chat-m",
                "ownerCharId": "char-m"
            })),
            200,
        )
        .await;
        assert_eq!(cancel_done["aborted"], 0);
        assert_eq!(api.job(&main_id).await["status"], "done");
        assert_eq!(api.reader(&main_id).await.bytes().await.unwrap(), "kept");
    });
}

#[test]
fn claim_rejects_unlisted_chat_until_root_lists_it() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let initial_db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&initial_db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        // Post an unlisted chat body before any root save references a2.
        json_response(
            api.post("/api/chat-content/A/1")
                .header("x-chat-id", "a2")
                .json(&chat("a2", "unlisted-reply")),
            200,
        )
        .await;

        let job_id = api.start("a2", "gen-unlisted", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        // Claim must be refused while a2 is absent from root database.bin.
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        // Once root save lists a2 as a stub, full_db merges a2's body and claim succeeds.
        let updated_db = json!({"characters":[{"chaId":"A","name":"A","chats":[
            {"id":"a1","name":"a1","_stub":true},
            {"id":"a2","name":"a2","_stub":true}
        ]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&updated_db, false).unwrap()),
            200,
        )
        .await;

        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
        let persisted = h.state.db.lock().unwrap().kv_get(DB_BLOB_KEY).unwrap().unwrap();
        let full = decode_risu_save(&persisted).unwrap();
        assert_eq!(full["characters"][0]["chats"][1]["message"][0]["data"], "unlisted-reply");
    });
}

#[test]
fn claim_rejects_after_warm_persist_guard_invalidation_without_timer() {
    exercise(|mut h| async move {
        let api = &h.api;
        let sess = api.post("/api/session").send().await.unwrap();
        assert_eq!(sess.status(), 200);
        let cookie = sess.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","old")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        // Trigger warm stub-flag-loss guard: drops _stub with no message, invalidating db_cache and timer.
        {
            let mut cache = h.state.cache.lock().unwrap();
            let entry = cache.db_cache.get_mut(&path).unwrap();
            entry["characters"][0]["chats"][0] = json!({"id":"a1","name":"a1"});
        }
        pocketrisu_server::chat_store::schedule_database_persist(&h.state, "test".to_string(), 60_000);
        json_response(api.post("/api/db/flush").header("cookie", &cookie), 500).await;
        assert!(h.state.cache.lock().unwrap().save_timer_gens.is_empty());
        let failed_flush = json_response(api.post("/api/db/flush").header("cookie", &cookie), 500).await;
        assert!(failed_flush["error"].as_str().unwrap().contains("lost _stub flag"));

        let job_id = api.start("a1", "gen-warm-fail", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 500).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        // A clean root write clears last_persist_failure and unblocks claim.
        let repaired = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","repaired")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&repaired, false).unwrap()),
            200,
        )
        .await;
        let flushed = json_response(api.post("/api/db/flush").header("cookie", &cookie), 200).await;
        assert_eq!(flushed["success"], true);
        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
    });
}

#[test]
fn out_of_order_cancel_tombstone_blocks_late_aux_admission() {
    exercise(|mut h| async move {
        let api = &h.api;
        let early = json_response(
            api.post(&format!("{JOBS}/cancel")).json(&json!({
                "generationId": "gen-early",
                "chatId": "aux-early",
                "ownerCharId": "char-e"
            })),
            200,
        )
        .await;
        assert_eq!(early["aborted"], 0);

        let late = json_response(
            api.create("aux-early", "gen-early", Some("char-e"), "aux"),
            409,
        )
        .await;
        assert_eq!(late["aborted"], true);
        assert!(timeout(Duration::from_millis(50), h.arrivals.recv()).await.is_err());
        let lookup = json_response(
            api.get(&format!("{JOBS}?generationId=gen-early&chatId=aux-early")),
            200,
        )
        .await;
        assert!(lookup["jobs"].as_array().unwrap().is_empty());
    });
}

#[test]
fn failed_root_write_preserves_unlisted_chat_posts_and_ttl_keeps_claim_blocked() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let initial_db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&initial_db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        json_response(
            api.post("/api/chat-content/A/1")
                .header("x-chat-id", "a2")
                .json(&chat("a2", "unlisted-reply")),
            200,
        )
        .await;

        let job_id = api.start("a2", "gen-unlisted-fail", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        // Fail the SQLite kv write on /api/write for database/database.bin.
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "CREATE TRIGGER fail_root_kv_ins BEFORE INSERT ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'disk full'); END;
                     CREATE TRIGGER fail_root_kv_upd BEFORE UPDATE ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
                )
                .unwrap();
        }
        let updated_db = json!({"characters":[{"chaId":"A","name":"A","chats":[
            {"id":"a1","name":"a1","_stub":true},
            {"id":"a2","name":"a2","_stub":true}
        ]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&updated_db, false).unwrap()),
            500,
        )
        .await;
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch("DROP TRIGGER fail_root_kv_ins; DROP TRIGGER fail_root_kv_upd;")
                .unwrap();
        }

        // The failed /api/write must neither drop the unlisted marker nor allow claiming.
        {
            let mut cache = h.state.cache.lock().unwrap();
            assert!(cache.unlisted_chat_posts.contains_key("A\0a2"));
            assert!(cache.last_persist_failure.is_some());
            // Also verify TTL expiry without root listing keeps both the unlisted marker and body in full_chat_store.
            if let Some(post) = cache.unlisted_chat_posts.get_mut("A\0a2") {
                post.at = 0;
            }
            let mut db_clone = initial_db.clone();
            pocketrisu_server::chat_store::init_chat_store_with_cache(&mut cache, &mut db_clone);
            assert!(cache.unlisted_chat_posts.contains_key("A\0a2"));
            assert_eq!(
                cache.full_chat_store.as_ref()
                    .and_then(|s| s.get("A"))
                    .and_then(|m| m.get("a2"))
                    .and_then(|c| c.value["message"][0]["data"].as_str()),
                Some("unlisted-reply"),
            );
            cache.last_persist_failure = None;
        }
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        // Even past TTL, writing a stale full root must keep the undurable marker,
        // keep refusing claims, and continue serving "unlisted-reply" on GET.
        let stale_with_a2 = json!({"characters":[{"chaId":"A","name":"A","chats":[
            chat("a1","first"),
            chat("a2","stale-v1")
        ]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&stale_with_a2, false).unwrap()),
            200,
        )
        .await;
        assert!(h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("A\0a2"));
        let get_after_stale = api.get("/api/chat-content/A/1").header("x-chat-id", "a2").send().await.unwrap();
        assert_eq!(get_after_stale.status(), 200);
        assert_eq!(
            decode_risu_save(&get_after_stale.bytes().await.unwrap()).unwrap()["message"][0]["data"],
            "unlisted-reply"
        );
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        // Once the root write commits the stub (hydrated from full_chat_store), the marker clears and claim succeeds.
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&updated_db, false).unwrap()),
            200,
        )
        .await;
        assert!(!h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("A\0a2"));
        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
        let persisted = h.state.db.lock().unwrap().kv_get(DB_BLOB_KEY).unwrap().unwrap();
        let full = decode_risu_save(&persisted).unwrap();
        assert_eq!(full["characters"][0]["chats"][1]["message"][0]["data"], "unlisted-reply");
    });
}

#[test]
fn full_root_write_rolls_back_legacy_plugin_storage() {
    use pocketrisu_server::plugin_storage::{kv_key_for, MIGRATED_MARKER_KEY};
    use pocketrisu_server::snapshots::list_snapshot_keys;

    exercise(|h| async move {
        let api = &h.api;
        let path = hex::encode(DB_BLOB_KEY);
        let write = |value: &Value| {
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(value, false).unwrap())
        };
        let mut etag = json_response(write(&json!({"characters": []})), 200).await["etag"]
            .as_str()
            .unwrap()
            .to_owned();
        let plugin_key = kv_key_for("legacyKey");

        for (previous, next) in [(None, "first"), (Some("first"), "second")] {
            let (saved_root, migration_marker, snapshots) = {
                let db = h.state.db.lock().unwrap();
                db.conn()
                    .execute_batch(
                        "CREATE TRIGGER fail_legacy_root_write BEFORE INSERT ON kv
                         WHEN NEW.key = 'database/database.bin'
                         BEGIN SELECT RAISE(ABORT, 'injected root write failure'); END;",
                    )
                    .unwrap();
                (
                    db.kv_get(DB_BLOB_KEY).unwrap(),
                    db.kv_get(MIGRATED_MARKER_KEY).unwrap(),
                    list_snapshot_keys(&db).unwrap(),
                )
            };
            let snapshot_state = || {
                let cache = h.state.cache.lock().unwrap();
                (cache.last_backup_time, cache.last_snapshot_stamp)
            };
            let snapshot_state_before = snapshot_state();
            let document = json!({
                "characters": [],
                "apiType": next,
                "pluginCustomStorage": {"legacyKey": next},
            });

            json_response(write(&document).header("x-if-match", &etag), 500).await;
            {
                let db = h.state.db.lock().unwrap();
                assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), saved_root);
                assert_eq!(db.kv_get(MIGRATED_MARKER_KEY).unwrap(), migration_marker);
                assert_eq!(list_snapshot_keys(&db).unwrap(), snapshots);
                assert_eq!(
                    db.kv_get(&plugin_key).unwrap(),
                    previous.map(|value| serde_json::to_vec(value).unwrap())
                );
                db.conn()
                    .execute_batch("DROP TRIGGER fail_legacy_root_write;")
                    .unwrap();
            }
            assert_eq!(snapshot_state(), snapshot_state_before);

            let result = json_response(write(&document).header("x-if-match", &etag), 200).await;
            etag = result["etag"].as_str().unwrap().to_owned();
            let db = h.state.db.lock().unwrap();
            assert_eq!(
                db.kv_get(&plugin_key).unwrap(),
                Some(serde_json::to_vec(next).unwrap())
            );
            let persisted = decode_risu_save(&db.kv_get(DB_BLOB_KEY).unwrap().unwrap()).unwrap();
            assert_eq!(persisted["pluginCustomStorage"], json!({}));
            assert_eq!(persisted["apiType"], next);
        }
    });
}

#[test]
fn generic_key_persist_does_not_clear_root_persist_failure() {
    exercise(|mut h| async move {
        let api = &h.api;
        let sess = api.post("/api/session").send().await.unwrap();
        assert_eq!(sess.status(), 200);
        let cookie = sess.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","old")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        {
            let mut cache = h.state.cache.lock().unwrap();
            let entry = cache.db_cache.get_mut(&path).unwrap();
            entry["characters"][0]["chats"][0] = json!({"id":"a1","name":"a1"});
        }
        pocketrisu_server::chat_store::schedule_database_persist(&h.state, "test".to_string(), 60_000);
        json_response(api.post("/api/db/flush").header("cookie", &cookie), 500).await;

        let job_id = api.start("a1", "gen-generic-persist", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        // Failing then succeeding on an unrelated generic key must not clear the root persist failure.
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "CREATE TRIGGER fail_other_kv_ins BEFORE INSERT ON kv WHEN NEW.key = 'other/file.bin' BEGIN SELECT RAISE(ABORT, 'generic disk full'); END;
                     CREATE TRIGGER fail_other_kv_upd BEFORE UPDATE ON kv WHEN NEW.key = 'other/file.bin' BEGIN SELECT RAISE(ABORT, 'generic disk full'); END;",
                )
                .unwrap();
        }
        let other_hex = hex::encode("other/file.bin");
        {
            let mut cache = h.state.cache.lock().unwrap();
            cache.db_cache.insert(other_hex.clone(), json!({"ok": false}));
        }
        pocketrisu_server::chat_store::schedule_generic_key_persist(
            &h.state,
            other_hex.clone(),
            "other/file.bin".to_string(),
            5,
        );
        for _ in 0..50 {
            let has_other_fail = h
                .state
                .cache
                .lock()
                .unwrap()
                .last_persist_failure
                .as_ref()
                .is_some_and(|f| f.source == "patch:other/file.bin");
            if has_other_fail {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(h
            .state
            .cache
            .lock()
            .unwrap()
            .last_persist_failure
            .as_ref()
            .is_some_and(|f| f.source == "patch:other/file.bin"));
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch("DROP TRIGGER fail_other_kv_ins; DROP TRIGGER fail_other_kv_upd;")
                .unwrap();
        }
        {
            let mut cache = h.state.cache.lock().unwrap();
            cache.db_cache.insert(other_hex.clone(), json!({"ok": true}));
        }
        pocketrisu_server::chat_store::schedule_generic_key_persist(
            &h.state,
            other_hex,
            "other/file.bin".to_string(),
            5,
        );
        let mut persisted_other = false;
        for _ in 0..50 {
            if h.state.db.lock().unwrap().kv_get("other/file.bin").unwrap().is_some() {
                persisted_other = true;
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(persisted_other);
        assert!(h.state.cache.lock().unwrap().root_persist_failure.is_some());
        assert!(h.state.cache.lock().unwrap().last_persist_failure.is_some());
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 500).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
    });
}

#[test]
fn archived_activation_ram_body_does_not_clear_unlisted_marker() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let stub_db = json!({
            "characters": [],
            "nodeOnlyArchivedCharacters": [{"chaId":"A","archivedAt":12345,"name":"A"}]
        });
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&stub_db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        {
            let mut cache = h.state.cache.lock().unwrap();
            cache.pending_activations.insert("A".to_string(), 12345);
        }
        json_response(
            api.post("/api/chat-content/A/0")
                .header("x-chat-id", "a-act")
                .json(&chat("a-act", "pending-activation-body")),
            200,
        )
        .await;

        let job_id = api.start("a-act", "gen-act", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        // Rebuilding store with archived A still unlisted in characters keeps unlisted marker in RAM.
        {
            let mut cache = h.state.cache.lock().unwrap();
            let mut db_clone = stub_db.clone();
            pocketrisu_server::chat_store::init_chat_store_with_cache(&mut cache, &mut db_clone);
            assert!(cache.unlisted_chat_posts.contains_key("A\0a-act"));
        }
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        // Once root commits A into characters with a-act, marker clears and claim succeeds.
        let committed_db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a-act","pending-activation-body")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&committed_db, false).unwrap()),
            200,
        )
        .await;
        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
    });
}

#[test]
fn unlisted_chat_obligation_persists_across_restart_until_root_commit_or_explicit_delete() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("pocketrisu-restart-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let dir_path = dir.0.clone();
    rt.block_on(async move {
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let initial_db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first")]}]});

        let (job_keep, job_del) = {
            let mut h = Harness::new(&dir_path).await;
            assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
            json_response(
                h.api.post("/api/write")
                    .header("file-path", &path)
                    .header("content-type", "application/octet-stream")
                    .body(encode_risu_save_legacy(&initial_db, false).unwrap()),
                200,
            )
            .await;
            h.api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

            json_response(
                h.api.post("/api/chat-content/A/1")
                    .header("x-chat-id", "a-keep")
                    .json(&chat("a-keep", "keep-body")),
                200,
            )
            .await;
            json_response(
                h.api.post("/api/chat-content/B/0")
                    .header("x-chat-id", "b-del")
                    .json(&chat("b-del", "del-body")),
                200,
            )
            .await;

            let jk = h.api.start("a-keep", "gen-keep", Some("A"), "main").await;
            let lk = h.arrivals.recv().await.unwrap();
            lk.headers.send(()).unwrap();
            lk.frames.send(Bytes::from_static(b"ok-k")).await.unwrap();
            drop(lk.frames);
            h.api.until(&jk, |j| j["status"] == "done").await;

            let jd = h.api.start("b-del", "gen-del", Some("B"), "main").await;
            let ld = h.arrivals.recv().await.unwrap();
            ld.headers.send(()).unwrap();
            ld.frames.send(Bytes::from_static(b"ok-d")).await.unwrap();
            drop(ld.frames);
            h.api.until(&jd, |j| j["status"] == "done").await;

            json_response(h.api.post(&format!("{JOBS}/{jk}/claim")), 409).await;
            drop(h);
            (jk, jd)
        };

        // Cold restart against the exact same save directory must still block missing-chat/bare claim.
        let h2 = Harness::new(&dir_path).await;
        assert_eq!(h2.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(h2.api.post(&format!("{JOBS}/{job_keep}/claim")), 409).await;
        json_response(
            h2.api.post(&format!("{JOBS}/{job_keep}/claim")).json(&json!({"reason": "missing-chat"})),
            409,
        )
        .await;
        assert_eq!(h2.api.job(&job_keep).await["claimed"], false);

        // Explicit deletion reason clears the obligation for b-del and claims it.
        json_response(
            h2.api.post(&format!("{JOBS}/{job_del}/claim")).json(&json!({"reason": "chat-deleted"})),
            200,
        )
        .await;
        assert_eq!(h2.api.job(&job_del).await["claimed"], true);

        // Durable root commit listing a-keep clears a-keep's obligation and lets claim succeed.
        let full_db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first"), chat("a-keep","keep-body")]}]});
        json_response(
            h2.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&full_db, false).unwrap()),
            200,
        )
        .await;
        h2.api.claim(&job_keep).await;
        assert_eq!(h2.api.job(&job_keep).await["claimed"], true);
    });
}

#[test]
fn plugin_migration_write_failure_records_root_failure_and_blocks_claim() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","old")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap();

        let job_id = api.start("a1", "gen-plugin-mig", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn
                .conn()
                .execute_batch(
                    "CREATE TRIGGER fail_plugin_kv BEFORE INSERT ON kv WHEN NEW.key LIKE 'plugin-storage/%' BEGIN SELECT RAISE(ABORT, 'plugin write failed'); END;",
                )
                .unwrap();
        }
        let with_plugin = json!({
            "characters":[{"chaId":"A","name":"A","chats":[chat("a1","with-reply")]}],
            "pluginCustomStorage": {"k": "v"}
        });
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&with_plugin, false).unwrap()),
            500,
        )
        .await;
        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn.conn().execute_batch("DROP TRIGGER fail_plugin_kv;").unwrap();
        }
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 500).await;
        assert_eq!(api.job(&job_id).await["claimed"], false);

        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        api.claim(&job_id).await;
        assert_eq!(api.job(&job_id).await["claimed"], true);
    });
}

#[test]
fn duplicate_cancel_at_capacity_preserves_other_tombstones() {
    exercise(|mut h| async move {
        let api = &h.api;
        for i in 0..512 {
            let res = json_response(
                api.post(&format!("{JOBS}/cancel")).json(&json!({
                    "generationId": format!("gen-{i}"),
                    "chatId": "chat-cap",
                    "ownerCharId": "char-c"
                })),
                200,
            )
            .await;
            assert_eq!(res["aborted"], 0);
        }
        // Duplicate cancellation of gen-511 must not evict gen-0.
        json_response(
            api.post(&format!("{JOBS}/cancel")).json(&json!({
                "generationId": "gen-511",
                "chatId": "chat-cap",
                "ownerCharId": "char-c"
            })),
            200,
        )
        .await;
        let late = json_response(
            api.create("chat-cap", "gen-0", Some("char-c"), "aux"),
            409,
        )
        .await;
        assert_eq!(late["aborted"], true);
        assert!(timeout(Duration::from_millis(50), h.arrivals.recv()).await.is_err());
    });
}

#[test]
fn patch_ordering_and_cross_character_obligations_survive_restart() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("pocketrisu-patch-order-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let dir_path = dir.0.clone();
    rt.block_on(async move {
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let initial_db = json!({
            "characters":[
                {"chaId":"A","name":"A","chats":[chat("a1","a-first")]},
                {"chaId":"B","name":"B","chats":[chat("b1","b-first")]}
            ]
        });

        let (job_a, job_b) = {
            let mut h = Harness::new(&dir_path).await;
            assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
            json_response(
                h.api.post("/api/write")
                    .header("file-path", &path)
                    .header("content-type", "application/octet-stream")
                    .body(encode_risu_save_legacy(&initial_db, false).unwrap()),
                200,
            )
            .await;
            let raw_read = h.api.get("/api/read").header("file-path", &path).send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
            let mut norm_read = normalize_json(&decode_risu_save(&raw_read).unwrap());
            let hash1 = calculate_hash_hex(&norm_read);

            // Case 1: PATCH lists stub A/a-new BEFORE POST /api/chat-content arrives.
            json_response(
                h.api.post("/api/patch")
                    .header("file-path", &path)
                    .json(&json!({
                        "patch": [{"op":"add","path":"/characters/0/chats/-","value":{"id":"a-new","name":"a-new","_stub":true}}],
                        "expectedHash": hash1,
                    })),
                200,
            )
            .await;
            norm_read["characters"][0]["chats"]
                .as_array_mut()
                .unwrap()
                .push(json!({"id":"a-new","name":"a-new","_stub":true}));
            let hash2 = calculate_hash_hex(&normalize_json(&norm_read));

            json_response(
                h.api.post("/api/chat-content/A/1")
                    .header("x-chat-id", "a-new")
                    .json(&chat("a-new", "body-a-new")),
                200,
            )
            .await;
            assert!(h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("A\0a-new"));

            // Case 2: B POSTs before PATCH lists stub B/b-new; PATCH must not retire unlisted obligation.
            json_response(
                h.api.post("/api/chat-content/B/1")
                    .header("x-chat-id", "b-new")
                    .json(&chat("b-new", "body-b-new")),
                200,
            )
            .await;
            json_response(
                h.api.post("/api/patch")
                    .header("file-path", &path)
                    .json(&json!({
                        "patch": [{"op":"add","path":"/characters/1/chats/-","value":{"id":"b-new","name":"b-new","_stub":true}}],
                        "expectedHash": hash2,
                    })),
                200,
            )
            .await;
            assert!(h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("B\0b-new"));

            let ja = h.api.start("a-new", "gen-a-new", Some("A"), "main").await;
            let la = h.arrivals.recv().await.unwrap();
            la.headers.send(()).unwrap();
            la.frames.send(Bytes::from_static(b"reply-a")).await.unwrap();
            drop(la.frames);
            h.api.until(&ja, |j| j["status"] == "done").await;

            let jb = h.api.start("b-new", "gen-b-new", Some("B"), "main").await;
            let lb = h.arrivals.recv().await.unwrap();
            lb.headers.send(()).unwrap();
            lb.frames.send(Bytes::from_static(b"reply-b")).await.unwrap();
            drop(lb.frames);
            h.api.until(&jb, |j| j["status"] == "done").await;

            // Crash before debounce flush persists to SQLite.
            drop(h);
            (ja, jb)
        };

        let h2 = Harness::new(&dir_path).await;
        assert_eq!(h2.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(h2.api.post(&format!("{JOBS}/{job_a}/claim")), 409).await;
        json_response(h2.api.post(&format!("{JOBS}/{job_b}/claim")), 409).await;

        let committed_db = json!({
            "characters":[
                {"chaId":"A","name":"A","chats":[chat("a1","a-first"), chat("a-new","body-a-new")]},
                {"chaId":"B","name":"B","chats":[chat("b1","b-first"), chat("b-new","body-b-new")]}
            ]
        });
        json_response(
            h2.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&committed_db, false).unwrap()),
            200,
        )
        .await;
        h2.api.claim(&job_a).await;
        h2.api.claim(&job_b).await;
    });
}

async fn finish_job_done(
    h: &mut Harness,
    chat_id: &str,
    gen_id: &str,
    cha_id: Option<&str>,
) -> String {
    let id = h.api.start(chat_id, gen_id, cha_id, "main").await;
    let lane = h.arrivals.recv().await.unwrap();
    lane.headers.send(()).unwrap();
    lane.frames.send(Bytes::from_static(b"done")).await.unwrap();
    drop(lane.frames);
    h.api.until(&id, |j| j["status"] == "done").await;
    id
}

#[test]
fn missing_chat_claim_requires_absence_and_durable_deletion_evidence() {
    exercise(|mut h| async move {
        let path = hex::encode(DB_BLOB_KEY);
        assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({
            "characters":[
                {"chaId":"A","name":"A","chats":[chat("a1","committed-a")]},
                {"chaId":"B","name":"B","chats":[chat("b1","to-archive")]},
                {"chaId":"C","name":"C","chats":[chat("c1","to-delete")]}
            ]
        });
        json_response(
            h.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;

        // Archive B first, keeping B's archive stub and C/c1 committed.
        let arch = json_response(h.api.post("/api/characters/B/archive").json(&json!({})), 200).await;
        let b_stub = arch["stub"].clone();
        let after_archive = json!({
            "characters":[
                {"chaId":"A","name":"A","chats":[chat("a1","committed-a")]},
                {"chaId":"C","name":"C","chats":[chat("c1","to-delete")]}
            ],
            "nodeOnlyArchivedCharacters":[b_stub]
        });
        json_response(
            h.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&after_archive, false).unwrap()),
            200,
        )
        .await;

        let ja = finish_job_done(&mut h, "a1", "g-a1", Some("A")).await;
        let jb = finish_job_done(&mut h, "b1", "g-b1", Some("B")).await;
        let ju = finish_job_done(&mut h, "never-existed", "g-u", Some("A")).await;
        let jc = finish_job_done(&mut h, "c1", "g-c1", Some("C")).await;
        let j_del_1 = finish_job_done(&mut h, "u-del", "g-ud1", Some("A")).await;
        let j_del_2 = finish_job_done(&mut h, "u-del", "g-ud2", Some("A")).await;

        // Clear RAM cache (cold state) and ensure missing-chat still blocks for committed, archived, and unknown chats.
        pocketrisu_server::chat_store::invalidate_db_cache(&h.state);
        for id in [&ja, &jb, &ju] {
            json_response(
                h.api.post(&format!("{JOBS}/{id}/claim")).json(&json!({"reason":"missing-chat"})),
                409,
            )
            .await;
            assert_eq!(h.api.job(id).await["claimed"], false);
        }

        // Removing C via root commit creates durable deletion evidence for C\0c1 (while archived B stays excluded).
        let after_delete_c = json!({
            "characters":[{"chaId":"A","name":"A","chats":[chat("a1","committed-a")]}],
            "nodeOnlyArchivedCharacters": after_archive["nodeOnlyArchivedCharacters"]
        });
        json_response(
            h.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&after_delete_c, false).unwrap()),
            200,
        )
        .await;
        json_response(
            h.api.post(&format!("{JOBS}/{jb}/claim")).json(&json!({"reason":"missing-chat"})),
            409,
        )
        .await;
        json_response(
            h.api.post(&format!("{JOBS}/{jc}/claim")).json(&json!({"reason":"missing-chat"})),
            200,
        )
        .await;
        assert_eq!(h.api.job(&jc).await["claimed"], true);

        // Explicit chat-deleted records durable evidence so subsequent missing-chat for another job on u-del succeeds.
        json_response(
            h.api.post(&format!("{JOBS}/{j_del_1}/claim")).json(&json!({"reason":"chat-deleted"})),
            200,
        )
        .await;
        json_response(
            h.api.post(&format!("{JOBS}/{j_del_2}/claim")).json(&json!({"reason":"missing-chat"})),
            200,
        )
        .await;
    });
}

#[test]
fn failed_obligation_writes_and_remove_preserve_ram_and_disk_state() {
    exercise(|mut h| async move {
        let api = &h.api;
        assert_eq!(api.post("/api/session").send().await.unwrap().status(), 200);
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first")]}]});
        json_response(
            api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
        json_response(
            api.post("/api/chat-content/A/1")
                .header("x-chat-id", "a-fail")
                .json(&chat("a-fail", "unlisted-body")),
            200,
        )
        .await;

        let job_id = api.start("a-fail", "gen-fail-del", Some("A"), "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        api.until(&job_id, |j| j["status"] == "done").await;

        // 1) Failing deleted-chat-ids SQLite write on chat-deleted claim must keep unlisted marker in RAM and SQLite.
        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn.conn().execute_batch(
                "CREATE TRIGGER fail_del_ins BEFORE INSERT ON kv WHEN NEW.key = 'config/deleted-chat-ids' BEGIN SELECT RAISE(ABORT, 'deleted write failed'); END;
                 CREATE TRIGGER fail_del_upd BEFORE UPDATE ON kv WHEN NEW.key = 'config/deleted-chat-ids' BEGIN SELECT RAISE(ABORT, 'deleted write failed'); END;",
            ).unwrap();
        }
        json_response(
            api.post(&format!("{JOBS}/{job_id}/claim")).json(&json!({"reason":"chat-deleted"})),
            500,
        )
        .await;
        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn.conn().execute_batch("DROP TRIGGER fail_del_ins; DROP TRIGGER fail_del_upd;").unwrap();
        }
        assert!(h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("A\0a-fail"));
        json_response(api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;

        // 2) Failing /api/remove on database/database.bin must roll back transaction and preserve RAM + obligations.
        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn.conn().execute_batch(
                "CREATE TRIGGER fail_rm_unlisted BEFORE DELETE ON kv WHEN OLD.key = 'config/unlisted-chat-posts' BEGIN SELECT RAISE(ABORT, 'remove blocked'); END;",
            ).unwrap();
        }
        json_response(
            api.get("/api/remove").header("file-path", &path),
            500,
        )
        .await;
        {
            let db_conn = h.state.db.lock().unwrap();
            db_conn.conn().execute_batch("DROP TRIGGER fail_rm_unlisted;").unwrap();
            assert!(db_conn.kv_get(DB_BLOB_KEY).unwrap().is_some());
            assert!(db_conn.kv_get(UNLISTED_CHAT_POSTS_KEY).unwrap().is_some());
        }
        assert!(h.state.cache.lock().unwrap().unlisted_chat_posts.contains_key("A\0a-fail"));
    });
}

#[test]
fn corrupt_obligation_row_fails_closed_without_wiping_and_retries() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let dir = Temp(std::env::temp_dir().join(format!("pocketrisu-corrupt-ob-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let dir_path = dir.0.clone();
    rt.block_on(async move {
        let path = hex::encode(DB_BLOB_KEY);
        let chat = |id: &str, data: &str| json!({"id":id,"name":id,"message":[{"role":"char","data":data}]});
        let db = json!({"characters":[{"chaId":"A","name":"A","chats":[chat("a1","first")]}]});

        let job_id = {
            let mut h = Harness::new(&dir_path).await;
            assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
            json_response(
                h.api.post("/api/write")
                    .header("file-path", &path)
                    .header("content-type", "application/octet-stream")
                    .body(encode_risu_save_legacy(&db, false).unwrap()),
                200,
            )
            .await;
            let jid = h.api.start("a1", "gen-corrupt", Some("A"), "main").await;
            let lane = h.arrivals.recv().await.unwrap();
            lane.headers.send(()).unwrap();
            lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
            drop(lane.frames);
            h.api.until(&jid, |j| j["status"] == "done").await;
            h.state.db.lock().unwrap().kv_set(UNLISTED_CHAT_POSTS_KEY, b"{corrupt-not-array").unwrap();
            drop(h);
            jid
        };

        // Restart must succeed cleanly, preserve corrupt bytes, and fail closed until recovered.
        let h2 = Harness::new(&dir_path).await;
        assert_eq!(h2.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(h2.api.post(&format!("{JOBS}/{job_id}/claim")), 500).await;
        json_response(
            h2.api.post("/api/chat-content/A/0")
                .header("x-chat-id", "a1")
                .json(&chat("a1", "updated")),
            500,
        )
        .await;
        assert_eq!(
            h2.state.db.lock().unwrap().kv_get(UNLISTED_CHAT_POSTS_KEY).unwrap().as_deref(),
            Some(b"{corrupt-not-array".as_slice())
        );

        // Once SQLite row becomes readable/valid again, queued claim retries loading and succeeds.
        h2.state.db.lock().unwrap().kv_set(UNLISTED_CHAT_POSTS_KEY, b"[]").unwrap();
        h2.api.claim(&job_id).await;
        assert_eq!(h2.api.job(&job_id).await["claimed"], true);

        // Root /api/write also fails closed on corrupt deleted-chat-ids without wiping bytes, then recovers.
        h2.state.db.lock().unwrap().kv_set(DELETED_CHAT_IDS_KEY, b"{corrupt-del").unwrap();
        // Force Deleted Chats state unloaded via direct restart? Even if Loaded in RAM, let's restart or write on next state:
        drop(h2);
        let h3 = Harness::new(&dir_path).await;
        assert_eq!(h3.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(
            h3.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            500,
        )
        .await;
        assert_eq!(
            h3.state.db.lock().unwrap().kv_get(DELETED_CHAT_IDS_KEY).unwrap().as_deref(),
            Some(b"{corrupt-del".as_slice())
        );
        h3.state.db.lock().unwrap().kv_set(DELETED_CHAT_IDS_KEY, b"[]").unwrap();
        json_response(
            h3.api.post("/api/write")
                .header("file-path", &path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db, false).unwrap()),
            200,
        )
        .await;
    });
}

#[test]
fn archive_row_does_not_forge_committed_chat_or_erase_unlisted_across_restart() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Temp(std::env::temp_dir().join(format!("pocketrisu-p9-f1-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let h1 = Harness::new(&root.0).await;
        assert_eq!(h1.api.post("/api/session").send().await.unwrap().status(), 200);
        let chat = |id: &str, data: &str| {
            json!({ "id": id, "name": id, "message": [{ "role": "char", "data": data }] })
        };
        let initial = json!({
            "characters": [
                { "chaId": "A", "name": "A", "chats": [chat("a1", "v1-archive")] },
            ]
        });
        let db_path = hex::encode(DB_BLOB_KEY);
        json_response(
            h1.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&initial, false).unwrap()),
            200,
        )
        .await;
        json_response(
            h1.api.post("/api/characters/A/archive").json(&json!({})),
            200,
        )
        .await;

        // Replace root database.bin on disk with bodiless _stub while archive/A row remains.
        let stubbed = json!({
            "characters": [
                { "chaId": "A", "name": "A", "chats": [{ "id": "a1", "name": "a1", "_stub": true }] },
            ]
        });
        h1.state
            .db
            .lock()
            .unwrap()
            .kv_set(DB_BLOB_KEY, &encode_risu_save_legacy(&stubbed, false).unwrap())
            .unwrap();
        drop(h1);

        let mut h2 = Harness::new(&root.0).await;
        assert_eq!(h2.api.post("/api/session").send().await.unwrap().status(), 200);
        let job_id = h2.api.start("a1", "g-a1", Some("A"), "main").await;
        let lane = h2.lanes(1).await.remove("g-a1").unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        h2.api.until(&job_id, |j| j["status"] == "done").await;

        json_response(
            h2.api
                .post("/api/chat-content/A/0")
                .header("x-chat-id", "a1")
                .json(&chat("a1", "v2-unlisted")),
            200,
        )
        .await;
        drop(h2);

        // Restart before flush: obligation must survive archive hydration so claim stays 409 until root commits.
        let h3 = Harness::new(&root.0).await;
        assert_eq!(h3.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(h3.api.post(&format!("{JOBS}/{job_id}/claim")), 409).await;

        // Case 1a: intervening stubbed write with unrelated setting hydrates durable v2-unlisted (not v1-archive).
        let mut stubbed = json!({
            "temperature": 99,
            "characters": [
                { "chaId": "A", "name": "A", "chats": [{ "id": "a1", "name": "a1", "_stub": true }] },
            ]
        });
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&stubbed, false).unwrap()),
            200,
        )
        .await;
        let got_v2_res = h3
            .api
            .get("/api/chat-content/A/0")
            .header("x-chat-id", "a1")
            .send()
            .await
            .unwrap();
        assert_eq!(got_v2_res.status(), 200);
        let got_v2 = decode_risu_save(&got_v2_res.bytes().await.unwrap()).unwrap();
        assert_eq!(got_v2["message"][0]["data"], "v2-unlisted");
        h3.api.claim(&job_id).await;
        drop(h3);

        // Case 1b: missing durable body row + intervening stubbed write hydrates older v1-archive; hash mismatch keeps claim 409.
        let stub_only = json!({
            "characters": [
                { "chaId": "A", "name": "A", "chats": [{ "id": "a1", "name": "a1", "_stub": true }] },
            ]
        });
        let h4_pre = Harness::new(&root.0).await;
        assert_eq!(h4_pre.api.post("/api/session").send().await.unwrap().status(), 200);
        let mut h4_pre = h4_pre;
        let job_1b = h4_pre.api.start("a1", "g-a1b", Some("A"), "main").await;
        let lane_1b = h4_pre.lanes(1).await.remove("g-a1b").unwrap();
        lane_1b.headers.send(()).unwrap();
        lane_1b.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_1b.frames);
        h4_pre.api.until(&job_1b, |j| j["status"] == "done").await;
        h4_pre
            .state
            .db
            .lock()
            .unwrap()
            .kv_set(DB_BLOB_KEY, &encode_risu_save_legacy(&stub_only, false).unwrap())
            .unwrap();
        drop(h4_pre);

        let h4 = Harness::new(&root.0).await;
        assert_eq!(h4.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(
            h4.api
                .post("/api/chat-content/A/0")
                .header("x-chat-id", "a1")
                .json(&chat("a1", "v3-unlisted")),
            200,
        )
        .await;
        h4.state
            .db
            .lock()
            .unwrap()
            .kv_del("config/unlisted-chat-body/A\0a1")
            .unwrap();
        drop(h4);

        let h5 = Harness::new(&root.0).await;
        assert_eq!(h5.api.post("/api/session").send().await.unwrap().status(), 200);
        stubbed["temperature"] = json!(101);
        json_response(
            h5.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&stubbed, false).unwrap()),
            200,
        )
        .await;
        json_response(h5.api.post(&format!("{JOBS}/{job_1b}/claim")), 409).await;

        let committed = json!({
            "characters": [
                { "chaId": "A", "name": "A", "chats": [chat("a1", "v3-unlisted")] },
            ]
        });
        json_response(
            h5.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&committed, false).unwrap()),
            200,
        )
        .await;
        h5.api.claim(&job_1b).await;
    });
}

#[test]
fn ownerless_chat_deleted_does_not_leak_wildcards_or_cross_owners() {
    exercise(|mut h| async move {
        assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
        let chat = |id: &str, data: &str| {
            json!({ "id": id, "name": id, "message": [{ "role": "char", "data": data }] })
        };
        let initial = json!({
            "characters": [
                { "chaId": "A", "name": "A", "chats": [chat("dup", "a-dup")] },
                { "chaId": "B", "name": "B", "chats": [chat("dup", "b-dup")] },
            ]
        });
        let db_path = hex::encode(DB_BLOB_KEY);
        json_response(
            h.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&initial, false).unwrap()),
            200,
        )
        .await;

        let mut job_ids: HashMap<&str, String> = HashMap::new();
        for (key, chat_name, gen, owner) in [
            ("ghost", "ghost", "g-ghost", None),
            ("b_ghost", "ghost", "g-bg", Some("B")),
            ("g2a", "ghost2", "g-g2a", Some("A")),
            ("g2b", "ghost2", "g-g2b", Some("B")),
            ("dup_ownerless", "dup", "g-dupo", None),
        ] {
            let id = h.api.start(chat_name, gen, owner, "main").await;
            let lane = h.arrivals.recv().await.unwrap();
            lane.headers.send(()).unwrap();
            lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
            drop(lane.frames);
            h.api.until(&id, |j| j["status"] == "done").await;
            job_ids.insert(key, id);
        }

        // Ownerless chat-deleted on unknown chat "ghost" claims 200 without creating a wildcard.
        let job_ghost = &job_ids["ghost"];
        let job_b_ghost = &job_ids["b_ghost"];
        let job_g2a = &job_ids["g2a"];
        let job_g2b = &job_ids["g2b"];
        let job_dup_ownerless = &job_ids["dup_ownerless"];

        json_response(
            h.api
                .post(&format!("{JOBS}/{job_ghost}/claim"))
                .json(&json!({ "reason": "chat-deleted" })),
            200,
        )
        .await;
        json_response(
            h.api
                .post(&format!("{JOBS}/{job_b_ghost}/claim"))
                .json(&json!({ "reason": "missing-chat" })),
            409,
        )
        .await;

        // Owner-qualified A chat-deleted on "ghost2" does not cross to B's missing-chat claim.
        json_response(
            h.api
                .post(&format!("{JOBS}/{job_g2a}/claim"))
                .json(&json!({ "reason": "chat-deleted" })),
            200,
        )
        .await;
        json_response(
            h.api
                .post(&format!("{JOBS}/{job_g2b}/claim"))
                .json(&json!({ "reason": "missing-chat" })),
            409,
        )
        .await;

        // Ownerless chat-deleted ambiguous across A & B fails closed with 409.
        json_response(
            h.api
                .post(&format!("{JOBS}/{job_dup_ownerless}/claim"))
                .json(&json!({ "reason": "chat-deleted" })),
            409,
        )
        .await;
    });
}

#[test]
fn save_folder_migrate_skips_reserved_obligation_keys() {
    exercise(|h| async move {
        h.state
            .db
            .lock()
            .unwrap()
            .kv_set("config/unlisted-chat-body/A\0old", br#"{"id":"old"}"#)
            .unwrap();
        let to_hex = |s: &str| -> String { s.as_bytes().iter().map(|b| format!("{b:02x}")).collect() };
        let import_dir = h.state.save_dir.join("migrate-src");
        fs::create_dir_all(&import_dir).unwrap();
        let db_bytes = encode_risu_save_legacy(&json!({ "characters": [] }), false).unwrap();
        fs::write(import_dir.join(to_hex(DB_BLOB_KEY)), db_bytes).unwrap();
        fs::write(
            import_dir.join(to_hex(UNLISTED_CHAT_POSTS_KEY)),
            br#"[{"chaId":"X","chatId":"x1"}]"#,
        )
        .unwrap();
        fs::write(
            import_dir.join(to_hex(DELETED_CHAT_IDS_KEY)),
            br#"[{"chaId":"X","chatId":"x1"}]"#,
        )
        .unwrap();
        fs::write(
            import_dir.join(to_hex("config/unlisted-chat-body/X\0x1")),
            br#"{"id":"x1","message":[{"role":"char","data":"forged"}]}"#,
        )
        .unwrap();

        let imported = pocketrisu_server::save_folder_migrate::import_hex_files_from_dir(
            &h.state,
            &import_dir,
        )
        .await
        .unwrap();
        assert_eq!(imported, 1);
        let db = h.state.db.lock().unwrap();
        assert!(db.kv_get(UNLISTED_CHAT_POSTS_KEY).unwrap().is_none());
        assert!(db.kv_get(DELETED_CHAT_IDS_KEY).unwrap().is_none());
        assert!(db.kv_get("config/unlisted-chat-body/A\0old").unwrap().is_none());
        assert!(db.kv_get("config/unlisted-chat-body/X\0x1").unwrap().is_none());
    });
}

#[test]
fn ownerless_chat_deleted_rejects_mismatched_caller_and_enforces_owner() {
    exercise(|mut h| async move {
        assert_eq!(h.api.post("/api/session").send().await.unwrap().status(), 200);
        let chat = |id: &str, data: &str| {
            json!({ "id": id, "name": id, "message": [{ "role": "char", "data": data }] })
        };
        let only_b = json!({
            "characters": [
                { "chaId": "B", "name": "B", "chats": [chat("dup", "b-dup")] },
            ]
        });
        let db_path = hex::encode(DB_BLOB_KEY);
        json_response(
            h.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&only_b, false).unwrap()),
            200,
        )
        .await;

        let job_id = h.api.start("dup", "g-solob", None, "main").await;
        let lane = h.arrivals.recv().await.unwrap();
        lane.headers.send(()).unwrap();
        lane.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane.frames);
        h.api.until(&job_id, |j| j["status"] == "done").await;

        let mismatch = json_response(
            h.api
                .post(&format!("{JOBS}/{job_id}/claim"))
                .json(&json!({ "reason": "chat-deleted", "ownerCharId": "A" })),
            409,
        )
        .await;
        assert_eq!(mismatch["code"], "CLAIM_OWNER_MISMATCH");
        assert!(h.state.db.lock().unwrap().kv_get(DELETED_CHAT_IDS_KEY).unwrap().is_none());

        json_response(
            h.api
                .post(&format!("{JOBS}/{job_id}/claim"))
                .json(&json!({ "reason": "chat-deleted", "ownerCharId": "B" })),
            200,
        )
        .await;
    });
}

#[test]
fn pending_sends_preserve_owner_and_user_message_id_and_migrate_legacy_pk() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Temp(std::env::temp_dir().join(format!("pocketrisu-jobs-p11-{}", uuid::Uuid::new_v4())));
    fs::create_dir_all(root.0.join("save")).unwrap();
    let legacy_created_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 10_000;
    {
        let legacy_conn = Connection::open(root.0.join("save").join("model-jobs.db")).unwrap();
        legacy_conn
            .execute_batch(&format!(
                "CREATE TABLE pending_sends (
                    chat_id TEXT PRIMARY KEY,
                    generation_id TEXT,
                    created_at INTEGER NOT NULL
                );
                INSERT INTO pending_sends (chat_id, generation_id, created_at) VALUES ('legacy', 'g-leg', {legacy_created_at});"
            ))
            .unwrap();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let h = Harness::new(&root.0).await;

        // Pending sends with EQUAL generationId ('g-leg') across NULL-owner legacy row and named owner B, plus stale-message DELETE and GET filters.
        let migrated_list = json_response(h.api.get(PENDING), 200).await;
        assert_eq!(
            migrated_list["pendingSends"],
            json!([{ "chatId": "legacy", "generationId": "g-leg", "ownerCharId": Value::Null, "userMessageId": Value::Null, "createdAt": legacy_created_at }])
        );

        json_response(
            h.api.post(PENDING).json(&json!({
                "chatId": "legacy",
                "generationId": "g-leg",
                "ownerCharId": "B",
                "userMessageId": "uB",
            })),
            200,
        )
        .await;
        assert_eq!(
            json_response(h.api.get(&format!("{PENDING}?chatId=legacy")), 200).await["pendingSends"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let hijack = json_response(
            h.api
                .post(&format!("{PENDING}/legacy/claim"))
                .json(&json!({ "generationId": "g-leg", "ownerCharId": "B", "userMessageId": "uB-wrong" })),
            200,
        )
        .await;
        assert_eq!(hijack["claimed"], false);

        // Stale-message DELETE removes 0 rows even when generationId and ownerCharId match.
        let del_stale_msg = h
            .api
            .client
            .delete(format!("{}{PENDING}/legacy?generationId=g-leg&ownerCharId=B&userMessageId=uB-wrong", h.api.base))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_stale_msg.status(), 200);
        assert_eq!(
            json_response(h.api.get(&format!("{PENDING}?chatId=legacy")), 200).await["pendingSends"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let del_legacy = h
            .api
            .client
            .delete(format!("{}{PENDING}/legacy?generationId=g-leg&ownerCharId=", h.api.base))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_legacy.status(), 200);
        let remain_legacy = json_response(h.api.get(&format!("{PENDING}?chatId=legacy")), 200).await;
        assert_eq!(remain_legacy["pendingSends"].as_array().unwrap().len(), 1);
        assert_eq!(remain_legacy["pendingSends"][0]["ownerCharId"], "B");
        assert_eq!(remain_legacy["pendingSends"][0]["userMessageId"], "uB");

        // Two simultaneous owners on 'dup'.
        for (gen, owner, umsg) in [("gA", "A", "uA"), ("gB", "B", "uB")] {
            json_response(
                h.api.post(PENDING).json(&json!({
                    "chatId": "dup",
                    "generationId": gen,
                    "ownerCharId": owner,
                    "userMessageId": umsg,
                })),
                200,
            )
            .await;
        }
        let only_a = json_response(h.api.get(&format!("{PENDING}?ownerCharId=A")), 200).await;
        assert_eq!(only_a["pendingSends"].as_array().unwrap().len(), 1);
        assert_eq!(only_a["pendingSends"][0]["generationId"], "gA");
        let by_gen = json_response(h.api.get(&format!("{PENDING}?generationId=gA")), 200).await;
        assert_eq!(by_gen["pendingSends"].as_array().unwrap().len(), 1);
        assert_eq!(by_gen["pendingSends"][0]["ownerCharId"], "A");
        let by_msg = json_response(h.api.get(&format!("{PENDING}?ownerCharId=B&userMessageId=uB")), 200).await;
        assert!(by_msg["pendingSends"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["chatId"] == "dup" && r["generationId"] == "gB"));
        let wrong_msg_filter = json_response(h.api.get(&format!("{PENDING}?ownerCharId=B&userMessageId=wrong-msg")), 200).await;
        assert!(wrong_msg_filter["pendingSends"].as_array().unwrap().is_empty());

        // Phase 13 Finding 6: Delayed legacy DELETE with explicit empty filters & createdAt preserves newer replacement row, and invalid createdAt returns 400.
        json_response(
            h.api.post(PENDING).json(&json!({ "chatId": "leg-repl", "ownerCharId": "A" })),
            200,
        ).await;
        let leg_listed = json_response(h.api.get(&format!("{PENDING}?chatId=leg-repl&ownerCharId=A")), 200).await;
        assert_eq!(leg_listed["pendingSends"].as_array().unwrap().len(), 1);
        let leg_ts = leg_listed["pendingSends"][0]["createdAt"].as_i64().unwrap();
        sleep(Duration::from_millis(20)).await;
        json_response(
            h.api.post(PENDING).json(&json!({
                "chatId": "leg-repl",
                "generationId": "g2",
                "ownerCharId": "A",
                "userMessageId": "u2",
            })),
            200,
        ).await;
        let delayed_leg_del = h
            .api
            .client
            .delete(format!(
                "{}{PENDING}/leg-repl?generationId=&ownerCharId=A&userMessageId=&createdAt={leg_ts}",
                h.api.base
            ))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(delayed_leg_del.status(), 200);
        let after_leg_del = json_response(h.api.get(&format!("{PENDING}?chatId=leg-repl&ownerCharId=A")), 200).await;
        assert_eq!(after_leg_del["pendingSends"].as_array().unwrap().len(), 1);
        assert_eq!(after_leg_del["pendingSends"][0]["generationId"], "g2");
        assert_eq!(after_leg_del["pendingSends"][0]["userMessageId"], "u2");
        let bad_del = h
            .api
            .client
            .delete(format!("{}{PENDING}/leg-repl?createdAt=bad", h.api.base))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(bad_del.status(), 400);
        json_response(
            h.api.post(&format!("{PENDING}/leg-repl/claim")).json(&json!({ "createdAt": -1 })),
            400,
        ).await;
        let cleanup_leg = h
            .api
            .client
            .delete(format!("{}{PENDING}/leg-repl?generationId=g2&ownerCharId=A&userMessageId=u2", h.api.base))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(cleanup_leg.status(), 200);

        // Phase 14 Finding 6 + Table timestamp isolation: identical row replaced at newer createdAt survives older DELETE/claim, and legacy null-gen row replaced with same userMessageId survives claim with generationId="".
        json_response(
            h.api.post(PENDING).json(&json!({ "chatId": "leg-iso", "generationId": "g-same", "ownerCharId": "A", "userMessageId": "u-same" })),
            200,
        ).await;
        let iso_ts1 = json_response(h.api.get(&format!("{PENDING}?chatId=leg-iso&ownerCharId=A")), 200).await["pendingSends"][0]["createdAt"].as_i64().unwrap();
        sleep(Duration::from_millis(20)).await;
        json_response(
            h.api.post(PENDING).json(&json!({ "chatId": "leg-iso", "generationId": "g-same", "ownerCharId": "A", "userMessageId": "u-same" })),
            200,
        ).await;
        assert_eq!(
            json_response(
                h.api.post(&format!("{PENDING}/leg-iso/claim")).json(&json!({ "generationId": "g-same", "ownerCharId": "A", "userMessageId": "u-same", "createdAt": iso_ts1 })),
                200,
            ).await["claimed"],
            false
        );
        assert_eq!(
            h.api.client
                .delete(format!("{}{PENDING}/leg-iso?generationId=g-same&ownerCharId=A&userMessageId=u-same&createdAt={iso_ts1}", h.api.base))
                .header("risu-auth", &h.api.token).send().await.unwrap().status(),
            200
        );
        assert_eq!(json_response(h.api.get(&format!("{PENDING}?chatId=leg-iso&ownerCharId=A")), 200).await["pendingSends"].as_array().unwrap().len(), 1);
        assert_eq!(
            h.api.client
                .delete(format!("{}{PENDING}/leg-iso?generationId=g-same&ownerCharId=A&userMessageId=u-same", h.api.base))
                .header("risu-auth", &h.api.token).send().await.unwrap().status(),
            200
        );

        json_response(
            h.api.post(PENDING).json(&json!({ "chatId": "leg-ui", "ownerCharId": "A", "userMessageId": "u-same" })),
            200,
        ).await;
        let ui_ts1 = json_response(h.api.get(&format!("{PENDING}?chatId=leg-ui&ownerCharId=A")), 200).await["pendingSends"][0]["createdAt"].as_i64().unwrap();
        sleep(Duration::from_millis(20)).await;
        json_response(
            h.api.post(PENDING).json(&json!({ "chatId": "leg-ui", "generationId": "g2", "ownerCharId": "A", "userMessageId": "u-same" })),
            200,
        ).await;
        assert_eq!(
            json_response(
                h.api.post(&format!("{PENDING}/leg-ui/claim")).json(&json!({ "generationId": "", "ownerCharId": "A", "userMessageId": "u-same", "createdAt": ui_ts1 })),
                200,
            ).await["claimed"],
            false
        );
        let remain_ui = json_response(h.api.get(&format!("{PENDING}?chatId=leg-ui&ownerCharId=A")), 200).await;
        assert_eq!(remain_ui["pendingSends"][0]["generationId"], "g2");
        assert_eq!(
            h.api.client
                .delete(format!("{}{PENDING}/leg-ui?generationId=g2&ownerCharId=A", h.api.base))
                .header("risu-auth", &h.api.token).send().await.unwrap().status(),
            200
        );

        let del_a = h
            .api
            .client
            .delete(format!("{}{PENDING}/dup?generationId=gA&ownerCharId=A", h.api.base))
            .header("risu-auth", &h.api.token)
            .send()
            .await
            .unwrap();
        assert_eq!(del_a.status(), 200);

        let wrong_msg = json_response(
            h.api
                .post(&format!("{PENDING}/dup/claim"))
                .json(&json!({ "generationId": "gB", "ownerCharId": "B", "userMessageId": "uB-old" })),
            200,
        )
        .await;
        assert_eq!(wrong_msg["claimed"], false);

        let right_b = json_response(
            h.api
                .post(&format!("{PENDING}/dup/claim"))
                .json(&json!({ "generationId": "gB", "ownerCharId": "B", "userMessageId": "uB" })),
            200,
        )
        .await;
        assert_eq!(right_b["claimed"], true);
        let right_b_leg = json_response(
            h.api
                .post(&format!("{PENDING}/legacy/claim"))
                .json(&json!({ "generationId": "g-leg", "ownerCharId": "B", "userMessageId": "uB" })),
            200,
        )
        .await;
        assert_eq!(right_b_leg["claimed"], true);
    });
}

#[test]
fn archive_reactivation_overlays_unlisted_snapshots_hashless_rejected_and_metadata_stubs_match() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let root = Temp(std::env::temp_dir().join(format!("pocketrisu-jobs-r11-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let chat = |id: &str, data: &str, name: &str| {
            json!({ "id": id, "name": name, "message": [{ "role": "char", "data": data }] })
        };
        let db_path = hex::encode(DB_BLOB_KEY);

        // Phase 1: Archive C -> activate -> POST c1 (v2-unlisted) + c2 (v2-brand-new) -> drop server before active root.
        let h1 = Harness::new(&root.0).await;
        assert_eq!(h1.api.post("/api/session").send().await.unwrap().status(), 200);
        let db_c = json!({ "characters": [{ "chaId": "C", "name": "C", "chats": [chat("c1", "v1-archive", "c1")] }] });
        json_response(
            h1.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db_c, false).unwrap()),
            200,
        )
        .await;
        let arch_c = json_response(h1.api.post("/api/characters/C/archive").json(&json!({})), 200).await;
        json_response(
            h1.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [], "nodeOnlyArchivedCharacters": [arch_c["stub"].clone()] }), false).unwrap()),
            200,
        )
        .await;
        json_response(h1.api.post("/api/characters/C/activate").json(&json!({})), 200).await;
        json_response(
            h1.api
                .post("/api/chat-content/C/0")
                .header("x-chat-id", "c1")
                .json(&chat("c1", "v2-unlisted", "C1")),
            200,
        )
        .await;
        json_response(
            h1.api
                .post("/api/chat-content/C/1")
                .header("x-chat-id", "c2")
                .json(&chat("c2", "v2-brand-new", "C2")),
            200,
        )
        .await;
        drop(h1);

        // Phase 2: Reactivate C without active root -> returns c1 + c2 stubs & GET serves v2-unlisted.
        let mut h2 = Harness::new(&root.0).await;
        assert_eq!(h2.api.post("/api/session").send().await.unwrap().status(), 200);
        let act = json_response(h2.api.post("/api/characters/C/activate").json(&json!({})), 200).await;
        let ids: Vec<String> = act["character"]["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["c1", "c2"]);
        let c1_res = h2.api.get("/api/chat-content/C/0").header("x-chat-id", "c1").send().await.unwrap();
        assert_eq!(c1_res.status(), 200);
        assert_eq!(decode_risu_save(&c1_res.bytes().await.unwrap()).unwrap()["message"][0]["data"], "v2-unlisted");
        let c2_res = h2.api.get("/api/chat-content/C/1").header("x-chat-id", "c2").send().await.unwrap();
        assert_eq!(c2_res.status(), 200);
        assert_eq!(decode_risu_save(&c2_res.bytes().await.unwrap()).unwrap()["message"][0]["data"], "v2-brand-new");

        // Phase 3: Hashless obligation stays 409 across archive-hydrated stubbed root until fresh POST + root commit.
        let db_d = json!({ "characters": [{ "chaId": "D", "name": "D", "chats": [chat("d1", "v1-archive", "d1")] }] });
        json_response(
            h2.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&db_d, false).unwrap()),
            200,
        )
        .await;
        json_response(h2.api.post("/api/characters/D/archive").json(&json!({})), 200).await;
        let job_d = h2.api.start("d1", "g-d1", Some("D"), "main").await;
        let lane_d = h2.lanes(1).await.remove("g-d1").unwrap();
        lane_d.headers.send(()).unwrap();
        lane_d.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_d.frames);
        h2.api.until(&job_d, |j| j["status"] == "done").await;
        {
            let db_lock = h2.state.db.lock().unwrap();
            db_lock.kv_set(
                DB_BLOB_KEY,
                &encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "D", "name": "D", "chats": [{ "id": "d1", "name": "d1", "_stub": true }] }] }), false).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                UNLISTED_CHAT_POSTS_KEY,
                br#"[{"chaId":"D","chatId":"d1","at":1234}]"#,
            ).unwrap();
        }
        drop(h2);

        let mut h3 = Harness::new(&root.0).await;
        assert_eq!(h3.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "temperature": 55, "characters": [{ "chaId": "D", "name": "D", "chats": [{ "id": "d1", "name": "d1", "_stub": true }] }] }), false).unwrap()),
            200,
        )
        .await;
        json_response(h3.api.post(&format!("{JOBS}/{job_d}/claim")), 409).await;

        json_response(
            h3.api
                .post("/api/chat-content/D/0")
                .header("x-chat-id", "d1")
                .json(&chat("d1", "v2-fresh", "D1")),
            200,
        )
        .await;
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "D", "name": "D", "chats": [chat("d1", "v2-fresh", "D1")] }] }), false).unwrap()),
            200,
        )
        .await;
        h3.api.claim(&job_d).await;

        // Phase 4: Renamed stub and nameless stub discharge hash; nameless stub preserves original chat name.
        let job_e = h3.api.start("e1", "g-e1", Some("E"), "main").await;
        let lane_e = h3.lanes(1).await.remove("g-e1").unwrap();
        lane_e.headers.send(()).unwrap();
        lane_e.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_e.frames);
        h3.api.until(&job_e, |j| j["status"] == "done").await;
        json_response(
            h3.api
                .post("/api/chat-content/E/0")
                .header("x-chat-id", "e1")
                .json(&chat("e1", "body-e1", "OrigName")),
            200,
        )
        .await;

        let job_f = h3.api.start("f1", "g-f1", Some("F"), "main").await;
        let lane_f = h3.lanes(1).await.remove("g-f1").unwrap();
        lane_f.headers.send(()).unwrap();
        lane_f.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_f.frames);
        h3.api.until(&job_f, |j| j["status"] == "done").await;
        json_response(
            h3.api
                .post("/api/chat-content/F/0")
                .header("x-chat-id", "f1")
                .json(&chat("f1", "body-f1", "KeepMyName")),
            200,
        )
        .await;

        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [
                        { "chaId": "D", "name": "D", "chats": [{ "id": "d1", "name": "d1", "_stub": true }] },
                        { "chaId": "E", "name": "E", "chats": [{ "id": "e1", "name": "Renamed", "folderId": "f2", "lastDate": 9999, "_stub": true }] },
                        { "chaId": "F", "name": "F", "chats": [{ "id": "f1", "_stub": true }] },
                    ]
                }), false).unwrap()),
            200,
        )
        .await;
        h3.api.claim(&job_e).await;
        h3.api.claim(&job_f).await;

        let read_e_res = h3.api.get("/api/chat-content/E/0").header("x-chat-id", "e1").send().await.unwrap();
        assert_eq!(read_e_res.status(), 200);
        let read_e = decode_risu_save(&read_e_res.bytes().await.unwrap()).unwrap();
        assert_eq!(read_e["name"], "Renamed");
        assert_eq!(read_e["folderId"], "f2");
        assert_eq!(read_e["lastDate"], 9999);

        // Independent modules-only stub edit discharges body hash and reads back modules.
        let job_m = h3.api.start("m1-chat", "g-m1", Some("M"), "main").await;
        let lane_m = h3.lanes(1).await.remove("g-m1").unwrap();
        lane_m.headers.send(()).unwrap();
        lane_m.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_m.frames);
        h3.api.until(&job_m, |j| j["status"] == "done").await;
        json_response(
            h3.api
                .post("/api/chat-content/M/0")
                .header("x-chat-id", "m1-chat")
                .json(&chat("m1-chat", "body-m1", "ModChat")),
            200,
        )
        .await;
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [
                        { "chaId": "D", "name": "D", "chats": [{ "id": "d1", "name": "d1", "_stub": true }] },
                        { "chaId": "E", "name": "E", "chats": [{ "id": "e1", "name": "Renamed", "folderId": "f2", "lastDate": 9999, "_stub": true }] },
                        { "chaId": "F", "name": "F", "chats": [{ "id": "f1", "_stub": true }] },
                        { "chaId": "M", "name": "M", "chats": [{ "id": "m1-chat", "modules": ["mod-a"], "_stub": true }] },
                    ]
                }), false).unwrap()),
            200,
        )
        .await;
        h3.api.claim(&job_m).await;
        let read_m_res = h3.api.get("/api/chat-content/M/0").header("x-chat-id", "m1-chat").send().await.unwrap();
        assert_eq!(read_m_res.status(), 200);
        assert_eq!(decode_risu_save(&read_m_res.bytes().await.unwrap()).unwrap()["modules"], json!(["mod-a"]));

        let read_f_res = h3.api.get("/api/chat-content/F/0").header("x-chat-id", "f1").send().await.unwrap();
        assert_eq!(read_f_res.status(), 200);
        assert_eq!(decode_risu_save(&read_f_res.bytes().await.unwrap()).unwrap()["name"], "KeepMyName");

        // Phase 12 Finding 1B: Shorter-prefix delta POST against 6-message chat returns 409 and preserves msg 6.
        let six_msgs: Vec<Value> = (0..6)
            .map(|i| json!({ "role": if i % 2 == 1 { "char" } else { "user" }, "data": format!("m-{i}"), "chatId": format!("id-{i}") }))
            .collect();
        json_response(
            h3.api
                .post("/api/chat-content/M/1")
                .header("x-chat-id", "delta-6")
                .json(&json!({ "id": "delta-6", "name": "Delta6", "message": six_msgs })),
            200,
        )
        .await;
        let five_fp = prefix_fingerprint(&message_fingerprints(&six_msgs[..5]), 5);
        for with_total in [false, true] {
            let mut req = h3
                .api
                .post("/api/chat-content/M/1")
                .header("x-chat-id", "delta-6")
                .header("x-chat-base-count", "5")
                .header("x-chat-base-fp", &five_fp)
                .header("content-type", "application/octet-stream");
            if with_total {
                req = req
                    .header("x-chat-base-total-count", "5")
                    .header("x-chat-base-total-fp", &five_fp);
            }
            let resp = req
                .body(encode_risu_save_legacy(&json!({ "id": "delta-6", "name": "Delta6", "message": [] }), false).unwrap())
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 409);
            assert_eq!(resp.json::<Value>().await.unwrap()["code"], "CHAT_DELTA_BASE_MISMATCH");
        }
        let read_d6 = h3.api.get("/api/chat-content/M/1").header("x-chat-id", "delta-6").send().await.unwrap();
        let decoded_d6 = decode_risu_save(&read_d6.bytes().await.unwrap()).unwrap();
        assert_eq!(decoded_d6["message"].as_array().unwrap().len(), 6);
        assert_eq!(decoded_d6["message"][5]["data"], "m-5");

        // Phase 12 Finding 2: Swapped scriptstate values produce distinct SHA-256 hashes (never retire different body).
        let job_swap = h3.api.start("swap-1", "g-swap", Some("S"), "main").await;
        let lane_swap = h3.lanes(1).await.remove("g-swap").unwrap();
        lane_swap.headers.send(()).unwrap();
        lane_swap.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_swap.frames);
        h3.api.until(&job_swap, |j| j["status"] == "done").await;
        let swap_v2 = json!({
            "id": "swap-1",
            "name": "Swap",
            "message": [{ "role": "char", "data": "same-msg" }],
            "scriptstate": { "mood": "calm", "location": "cafe" }
        });
        let swap_stale = json!({
            "id": "swap-1",
            "name": "Swap",
            "message": [{ "role": "char", "data": "same-msg" }],
            "scriptstate": { "mood": "cafe", "location": "calm" }
        });
        json_response(
            h3.api
                .post("/api/chat-content/S/0")
                .header("x-chat-id", "swap-1")
                .json(&swap_v2),
            200,
        )
        .await;
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "S", "name": "S", "chats": [swap_stale] }] }), false).unwrap()),
            200,
        )
        .await;
        json_response(h3.api.post(&format!("{JOBS}/{job_swap}/claim")), 409).await;
        let read_swap = decode_risu_save(&h3.api.get("/api/chat-content/S/0").header("x-chat-id", "swap-1").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(read_swap["scriptstate"], json!({ "mood": "calm", "location": "cafe" }));
        json_response(
            h3.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "S", "name": "S", "chats": [swap_v2] }] }), false).unwrap()),
            200,
        )
        .await;
        h3.api.claim(&job_swap).await;

        // Phase 12 Findings 3 & 9: >10min TTL body survives stale root write on immediate GET, and Phase 10 full-object hash discharges cleanly via snapshot.
        let legacy_named_chat = json!({ "id": "leg-h1", "name": "OldNamed", "message": [{ "role": "char", "data": "v2-ttl" }] });
        let legacy_full_hash = compute_legacy_full_chat_hash(&legacy_named_chat);
        let job_ttl = h3.api.start("leg-h1", "g-ttl", Some("H"), "main").await;
        let lane_ttl = h3.lanes(1).await.remove("g-ttl").unwrap();
        lane_ttl.headers.send(()).unwrap();
        lane_ttl.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_ttl.frames);
        h3.api.until(&job_ttl, |j| j["status"] == "done").await;
        {
            let db_lock = h3.state.db.lock().unwrap();
            let old_at = pocketrisu_server::chunk_store::now_ms() - 15 * 60 * 1000;
            db_lock.kv_set(
                UNLISTED_CHAT_POSTS_KEY,
                &serde_json::to_vec(&json!([{ "chaId": "H", "chatId": "leg-h1", "at": old_at, "hash": legacy_full_hash }])).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("H", "leg-h1"),
                &serde_json::to_vec(&legacy_named_chat).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                DB_BLOB_KEY,
                &encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "H", "name": "H", "chats": [chat("leg-h1", "v1-stale", "OldNamed")] }] }), false).unwrap(),
            ).unwrap();
        }
        drop(h3);

        let h4 = Harness::new(&root.0).await;
        assert_eq!(h4.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(
            h4.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "H", "name": "H", "chats": [chat("leg-h1", "v1-stale", "RenamedLater")] }] }), false).unwrap()),
            200,
        )
        .await;
        json_response(h4.api.post(&format!("{JOBS}/{job_ttl}/claim")), 409).await;
        let immediate_get = decode_risu_save(&h4.api.get("/api/chat-content/H/0").header("x-chat-id", "leg-h1").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(immediate_get["message"][0]["data"], "v2-ttl");
        // Headerless GET resolves disk slot ID back to full_chat_store body (Table line 33).
        let headerless_get = decode_risu_save(&h4.api.get("/api/chat-content/H/0").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(headerless_get["message"][0]["data"], "v2-ttl");
        json_response(
            h4.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "H", "name": "H", "chats": [{ "id": "leg-h1", "name": "RenamedLater", "message": [{ "role": "char", "data": "v2-ttl" }] }] }]
                }), false).unwrap()),
            200,
        )
        .await;
        h4.api.claim(&job_ttl).await;
        {
            let db_lock = h4.state.db.lock().unwrap();
            assert!(db_lock.kv_get(&unlisted_chat_body_key("H", "leg-h1")).unwrap().is_none());
        }

        // Phase 12 Finding 8 + Table item 5: Colliding archived chat ID activates deterministically across restart without duplicating, and corrupt snapshot fails 500.
        json_response(
            h4.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "ArchCol", "name": "ArchCol", "chats": [chat("shared-col", "v1-arch", "ColChat")] }]
                }), false).unwrap()),
            200,
        )
        .await;
        let arch_col = json_response(h4.api.post("/api/characters/ArchCol/archive").json(&json!({})), 200).await;
        json_response(
            h4.api
                .post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "LiveOwner", "name": "LiveOwner", "chats": [chat("shared-col", "live-data", "Live")] }],
                    "nodeOnlyArchivedCharacters": [arch_col["stub"].clone()]
                }), false).unwrap()),
            200,
        )
        .await;
        let act_col1 = json_response(h4.api.post("/api/characters/ArchCol/activate").json(&json!({})), 200).await;
        let renamed_col_id = act_col1["character"]["chats"][0]["id"].as_str().unwrap().to_string();
        assert_ne!(renamed_col_id, "shared-col");
        json_response(
            h4.api
                .post("/api/chat-content/ArchCol/0")
                .header("x-chat-id", &renamed_col_id)
                .json(&chat(&renamed_col_id, "v2-renamed-post", "ColChat")),
            200,
        )
        .await;
        drop(h4);

        let h5 = Harness::new(&root.0).await;
        assert_eq!(h5.api.post("/api/session").send().await.unwrap().status(), 200);
        let act_col2 = json_response(h5.api.post("/api/characters/ArchCol/activate").json(&json!({})), 200).await;
        let col_ids: Vec<String> = act_col2["character"]["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(col_ids, vec![renamed_col_id.clone()]);
        let read_col = decode_risu_save(&h5.api.get("/api/chat-content/ArchCol/0").header("x-chat-id", &renamed_col_id).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(read_col["message"][0]["data"], "v2-renamed-post");
        drop(h5);

        // Corrupt durable snapshot fails closed with 500 on activate.
        let mut h6 = Harness::new(&root.0).await;
        assert_eq!(h6.api.post("/api/session").send().await.unwrap().status(), 200);
        {
            let db_lock = h6.state.db.lock().unwrap();
            db_lock.kv_set(&unlisted_chat_body_key("ArchCol", &renamed_col_id), b"{corrupt-json").unwrap();
        }
        let act_corrupt = h6.api.post("/api/characters/ArchCol/activate").json(&json!({})).send().await.unwrap();
        assert_eq!(act_corrupt.status(), 500);

        // Phase 13 Table line 39: Legacy full-object hash refuses retirement on missing, malformed, and wrong-hash snapshot vectors.
        let vec_chat = json!({ "id": "leg-vec", "name": "VecOld", "message": [{ "role": "char", "data": "vec-v2" }] });
        let vec_full_hash = compute_legacy_full_chat_hash(&vec_chat);
        let job_vec = h6.api.start("leg-vec", "g-vec", Some("HV"), "main").await;
        let lane_vec = h6.lanes(1).await.remove("g-vec").unwrap();
        lane_vec.headers.send(()).unwrap();
        lane_vec.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_vec.frames);
        h6.api.until(&job_vec, |j| j["status"] == "done").await;
        drop(h6);

        let h7 = Harness::new(&root.0).await;
        assert_eq!(h7.api.post("/api/session").send().await.unwrap().status(), 200);
        {
            let db_lock = h7.state.db.lock().unwrap();
            db_lock.kv_set(
                UNLISTED_CHAT_POSTS_KEY,
                &serde_json::to_vec(&json!([{ "chaId": "HV", "chatId": "leg-vec", "at": pocketrisu_server::chunk_store::now_ms() - 1000, "hash": vec_full_hash }])).unwrap(),
            ).unwrap();
            db_lock.kv_del(&unlisted_chat_body_key("HV", "leg-vec")).unwrap();
            db_lock.kv_set(
                DB_BLOB_KEY,
                &encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "HV", "name": "HV", "chats": [vec_chat] }] }), false).unwrap(),
            ).unwrap();
        }
        drop(h7);

        let mut h8 = Harness::new(&root.0).await;
        assert_eq!(h8.api.post("/api/session").send().await.unwrap().status(), 200);
        // (1) Missing snapshot refuses retirement (claim stays 409).
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "HV", "name": "HV", "chats": [{ "id": "leg-vec", "name": "VecRenamed1", "message": [{ "role": "char", "data": "vec-v2" }] }] }] }), false).unwrap()),
            200,
        ).await;
        json_response(h8.api.post(&format!("{JOBS}/{job_vec}/claim")), 409).await;
        // (2) Malformed JSON snapshot refuses retirement.
        {
            let db_lock = h8.state.db.lock().unwrap();
            db_lock.kv_set(&unlisted_chat_body_key("HV", "leg-vec"), b"{bad-json").unwrap();
        }
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "HV", "name": "HV", "chats": [{ "id": "leg-vec", "name": "VecRenamed2", "message": [{ "role": "char", "data": "vec-v2" }] }] }] }), false).unwrap()),
            200,
        ).await;
        json_response(h8.api.post(&format!("{JOBS}/{job_vec}/claim")), 409).await;
        // (3) Wrong-hash snapshot refuses retirement.
        {
            let db_lock = h8.state.db.lock().unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("HV", "leg-vec"),
                &serde_json::to_vec(&json!({ "id": "leg-vec", "name": "VecOld", "message": [{ "role": "char", "data": "wrong-hash-body" }] })).unwrap(),
            ).unwrap();
        }
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "HV", "name": "HV", "chats": [{ "id": "leg-vec", "name": "VecRenamed3", "message": [{ "role": "char", "data": "vec-v2" }] }] }] }), false).unwrap()),
            200,
        ).await;
        json_response(h8.api.post(&format!("{JOBS}/{job_vec}/claim")), 409).await;

        // Phase 13 Finding 3A: Empty-base (0) delta POST protection.
        let empty_fp = prefix_fingerprint(&[], 0);
        json_response(
            h8.api.post("/api/chat-content/E/0").header("x-chat-id", "empty-c").json(&json!({ "id": "empty-c", "name": "E", "message": [] })),
            200,
        ).await;
        json_response(
            h8.api.post("/api/chat-content/E/0").header("x-chat-id", "empty-c").json(&json!({ "id": "empty-c", "name": "E", "message": [{ "role": "user", "data": "remote-first", "chatId": "rf1" }] })),
            200,
        ).await;
        json_response(
            h8.api
                .post("/api/chat-content/E/0")
                .header("x-chat-id", "empty-c")
                .header("x-chat-base-count", "0")
                .header("x-chat-base-fp", &empty_fp)
                .header("x-chat-base-total-count", "0")
                .header("x-chat-base-total-fp", &empty_fp)
                .json(&json!({ "id": "empty-c", "name": "E", "message": [{ "role": "user", "data": "stale-empty", "chatId": "se1" }] })),
            409,
        ).await;
        json_response(
            h8.api.post("/api/chat-content/E/0").header("x-chat-id", "empty-c2").json(&json!({ "id": "empty-c2", "name": "E2", "message": [] })),
            200,
        ).await;
        json_response(
            h8.api
                .post("/api/chat-content/E/0")
                .header("x-chat-id", "empty-c2")
                .header("x-chat-base-count", "0")
                .header("x-chat-base-fp", &empty_fp)
                .header("x-chat-base-total-count", "0")
                .header("x-chat-base-total-fp", &empty_fp)
                .json(&json!({ "id": "empty-c2", "name": "E2", "message": [{ "role": "user", "data": "first-delta", "chatId": "fd1" }] })),
            200,
        ).await;
        let read_empty2 = decode_risu_save(&h8.api.get("/api/chat-content/E/0").header("x-chat-id", "empty-c2").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(read_empty2["message"][0]["data"], "first-delta");

        // Phase 13 Finding 7: Shared fixed-vector SHA-256 parity + own __proto__ root-commit non-collision.
        let vec1: Value = serde_json::from_str(r#"{"id":"v1","name":"Ignored","lastDate":123,"folderId":"f1","modules":["m"],"_stub":true,"message":[{"role":"char","data":"안녕😀"}],"scriptstate":{"10":1,"2":2,"안녕":"세상","😀":"emoji","neg":-0,"frac":1e-7}}"#).unwrap();
        let proto_obj: Value = serde_json::from_str(r#"{"id":"v2","message":[],"scriptstate":{"__proto__":"own"}}"#).unwrap();
        let empty_state: Value = serde_json::from_str(r#"{"id":"v2","message":[],"scriptstate":{}}"#).unwrap();
        let big_int_obj: Value = serde_json::from_str(r#"{"id":"v3","message":[],"big":9007199254740993}"#).unwrap();
        let big_rounded: Value = serde_json::from_str(r#"{"id":"v3","message":[],"big":9007199254740992}"#).unwrap();
        assert_eq!(compute_chat_content_hash(&vec1), "v2:f7e8c8fa984cde7a568e681db70b83ab13d49be7665062a124a34b25d9734c84");
        assert_eq!(compute_chat_content_hash(&proto_obj), "v2:427bdd06e33c36ad810a4f49be12fd960e391b9979a069942a5c3e834b9ebd9b");
        assert_eq!(compute_chat_content_hash(&empty_state), "v2:97cc4d29a2c331b84ad644488eff3ab73364d91a3325dd4ccd9378d4f1525bac");
        assert_eq!(compute_chat_content_hash(&big_int_obj), "v2:793436249b026eb0925bf0cfd786c5bb9c5bada1f9cac357f12c1c5be3b317b8");
        assert_eq!(compute_chat_content_hash(&big_int_obj), compute_chat_content_hash(&big_rounded));

        let job_proto = h8.api.start("proto-1", "g-proto", Some("P"), "main").await;
        let lane_proto = h8.lanes(1).await.remove("g-proto").unwrap();
        lane_proto.headers.send(()).unwrap();
        lane_proto.frames.send(Bytes::from_static(b"ok")).await.unwrap();
        drop(lane_proto.frames);
        h8.api.until(&job_proto, |j| j["status"] == "done").await;
        let proto_post: Value = serde_json::from_str(r#"{"id":"proto-1","name":"P","message":[{"role":"char","data":"p"}],"scriptstate":{"__proto__":"own"}}"#).unwrap();
        json_response(
            h8.api.post("/api/chat-content/P/0").header("x-chat-id", "proto-1").json(&proto_post),
            200,
        ).await;
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "P", "name": "P", "chats": [{ "id": "proto-1", "name": "P", "message": [{ "role": "char", "data": "p" }], "scriptstate": {} }] }] }), false).unwrap()),
            200,
        ).await;
        json_response(h8.api.post(&format!("{JOBS}/{job_proto}/claim")), 409).await;
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "P", "name": "P", "chats": [{ "id": "proto-1", "name": "P", "_stub": true }] }] }), false).unwrap()),
            200,
        ).await;
        h8.api.claim(&job_proto).await;

        // Phase 13 Finding 8: Archive retry where collision appears BETWEEN activation #1 and #2 migrates unlisted snapshot atomically.
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "RetryCol", "name": "RetryCol", "chats": [chat("x-col", "v1-orig", "XCol")] }] }), false).unwrap()),
            200,
        ).await;
        let retry_arch = json_response(h8.api.post("/api/characters/RetryCol/archive").json(&json!({})), 200).await;
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [],
                    "nodeOnlyArchivedCharacters": [retry_arch["stub"].clone()],
                }), false).unwrap()),
            200,
        ).await;
        let act_retry1 = json_response(h8.api.post("/api/characters/RetryCol/activate").json(&json!({})), 200).await;
        assert_eq!(act_retry1["character"]["chats"][0]["id"], "x-col");
        json_response(
            h8.api.post("/api/chat-content/RetryCol/0").header("x-chat-id", "x-col").json(&chat("x-col", "v2-uncommitted", "XCol")),
            200,
        ).await;
        json_response(
            h8.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "Stealer", "name": "Stealer", "chats": [chat("x-col", "stealer-body", "Stolen")] }],
                    "nodeOnlyArchivedCharacters": [retry_arch["stub"].clone()],
                }), false).unwrap()),
            200,
        ).await;
        let act_retry2 = json_response(h8.api.post("/api/characters/RetryCol/activate").json(&json!({})), 200).await;
        let migrated_id = act_retry2["character"]["chats"][0]["id"].as_str().unwrap().to_string();
        assert_ne!(migrated_id, "x-col");
        let migrated_get = decode_risu_save(&h8.api.get("/api/chat-content/RetryCol/0").header("x-chat-id", &migrated_id).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(migrated_get["message"][0]["data"], "v2-uncommitted");
        {
            let db_lock = h8.state.db.lock().unwrap();
            assert!(db_lock.kv_get(&unlisted_chat_body_key("RetryCol", "x-col")).unwrap().is_none());
            assert!(db_lock.kv_get(&unlisted_chat_body_key("RetryCol", &migrated_id)).unwrap().is_some());
        }
        drop(h8);

        let h9 = Harness::new(&root.0).await;
        assert_eq!(h9.api.post("/api/session").send().await.unwrap().status(), 200);
        let act_retry3 = json_response(h9.api.post("/api/characters/RetryCol/activate").json(&json!({})), 200).await;
        let ids3: Vec<String> = act_retry3["character"]["chats"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids3, vec![migrated_id.clone()]);
        let migrated_get3 = decode_risu_save(&h9.api.get("/api/chat-content/RetryCol/0").header("x-chat-id", &migrated_id).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(migrated_get3["message"][0]["data"], "v2-uncommitted");
        drop(h9);

        // Phase 13 Finding 9: Cold start without database/database.bin serves acknowledged unlisted body.
        let fresh_root = Temp(std::env::temp_dir().join(format!("pocketrisu-cold-nodb-{}", uuid::Uuid::new_v4())));
        fs::create_dir_all(&fresh_root.0).unwrap();
        let h_cold1 = Harness::new(&fresh_root.0).await;
        assert_eq!(h_cold1.api.post("/api/session").send().await.unwrap().status(), 200);
        json_response(
            h_cold1.api.post("/api/chat-content/ColdNoDb/0").header("x-chat-id", "cold-1").json(&chat("cold-1", "acknowledged-no-db", "Cold")),
            200,
        ).await;
        drop(h_cold1);
        let h_cold2 = Harness::new(&fresh_root.0).await;
        let h_cold2_sess = h_cold2.api.post("/api/session").send().await.unwrap();
        assert_eq!(h_cold2_sess.status(), 200);
        let h_cold2_cookie = h_cold2_sess
            .headers()
            .get(reqwest::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let cold_res = h_cold2.api.get("/api/chat-content/ColdNoDb/0").header("x-chat-id", "cold-1").send().await.unwrap();
        assert_eq!(cold_res.status(), 200);
        let cold_get = decode_risu_save(&cold_res.bytes().await.unwrap()).unwrap();
        assert_eq!(cold_get["message"][0]["data"], "acknowledged-no-db");

        // Phase 14 Finding 3 + Table line 35: x-chat-server-count/fp headers & strict decimal count grammar.
        let legacy_no_id_chat = json!({ "id": "leg-serv-ver", "name": "LegVer", "message": [{ "role": "user", "data": "no-id-msg", "time": 1 }] });
        json_response(
            h_cold2.api.post("/api/chat-content/LSV/0").header("x-chat-id", "leg-serv-ver").json(&legacy_no_id_chat),
            200,
        ).await;
        let ver_get_res = h_cold2.api.get("/api/chat-content/LSV/0").header("x-chat-id", "leg-serv-ver").send().await.unwrap();
        assert_eq!(ver_get_res.status(), 200);
        let srv_count = ver_get_res.headers().get("x-chat-server-count").unwrap().to_str().unwrap().to_string();
        let srv_fp = ver_get_res.headers().get("x-chat-server-fp").unwrap().to_str().unwrap().to_string();
        assert_eq!(srv_count, "1");
        assert!(!srv_fp.is_empty());
        for bad_count in ["", "1e2", "0x1", "+1", "-1"] {
            json_response(
                h_cold2.api.post("/api/chat-content/LSV/0")
                    .header("x-chat-id", "leg-serv-ver")
                    .header("x-chat-base-count", bad_count)
                    .header("x-chat-base-fp", &srv_fp)
                    .json(&json!({ "id": "leg-serv-ver", "name": "LegVer", "note": "bad-count", "message": [] })),
                409,
            ).await;
            json_response(
                h_cold2.api.post("/api/chat-content/LSV/0")
                    .header("x-chat-id", "leg-serv-ver")
                    .header("x-chat-base-count", &srv_count)
                    .header("x-chat-base-fp", &srv_fp)
                    .header("x-chat-base-total-count", bad_count)
                    .header("x-chat-base-total-fp", &srv_fp)
                    .json(&json!({ "id": "leg-serv-ver", "name": "LegVer", "note": "bad-total", "message": [] })),
                409,
            ).await;
        }
        json_response(
            h_cold2.api.post("/api/chat-content/LSV/0")
                .header("x-chat-id", "leg-serv-ver")
                .header("x-chat-base-count", &srv_count)
                .header("x-chat-base-fp", &srv_fp)
                .header("x-chat-base-total-count", &srv_count)
                .header("x-chat-base-total-fp", &srv_fp)
                .json(&json!({ "id": "leg-serv-ver", "name": "LegVer", "note": "meta-ok", "message": [] })),
            200,
        ).await;

        // Phase 14 Finding 7 & 8: Binary encode/decode preserves own __proto__/__proto_, decimal 0.9007199254740993 float_roundtrip, & big int delta parity.
        let dec_obj: Value = serde_json::from_str(r#"{"id":"dec-1","message":[],"val":0.9007199254740993}"#).unwrap();
        assert_eq!(compute_chat_content_hash(&dec_obj), "v2:5162737d866efc69b7d19184f19fceff6f28a56139eb4f2f6328890d4f9d8b2a");
        let big_msg: Value = serde_json::from_str(r#"{"role":"char","data":"big","big":9007199254740993}"#).unwrap();
        assert_eq!(prefix_fingerprint(&message_fingerprints(&[big_msg]), 1), "827f27813f8f7e97");
        let bin_proto: Value = serde_json::from_str(r#"{"id":"proto-bin","name":"PB","message":[{"role":"char","data":"big","big":9007199254740993}],"scriptstate":{"__proto__":"s1","__proto_":"s2","ok":7}}"#).unwrap();
        json_response(
            h_cold2.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [] }), false).unwrap()),
            200,
        ).await;
        json_response(
            h_cold2.api.post("/api/chat-content/PB/0")
                .header("x-chat-id", "proto-bin")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&bin_proto, false).unwrap()),
            200,
        ).await;
        json_response(
            h_cold2.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "PB", "name": "PB", "chats": [{ "id": "proto-bin", "name": "PB", "_stub": true }] }] }), false).unwrap()),
            200,
        ).await;
        let dec_raw_json: Value = serde_json::from_str(r#"{"id":"dec-1","message":[],"val":0.9007199254740993}"#).unwrap();
        json_response(
            h_cold2.api.post("/api/chat-content/F8Dec/0").header("x-chat-id", "dec-1").json(&dec_raw_json),
            200,
        ).await;
        json_response(
            h_cold2.api.post("/api/chat-content/PB/0")
                .header("x-chat-id", "proto-bin")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", "827f27813f8f7e97")
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", "827f27813f8f7e97")
                .json(&json!({ "id": "proto-bin", "name": "PB", "message": [{ "role": "user", "data": "delta-after-big", "chatId": "dab-1" }], "scriptstate": bin_proto["scriptstate"].clone() })),
            200,
        ).await;
        assert_eq!(h_cold2.api.post("/api/db/flush").header("cookie", &h_cold2_cookie).send().await.unwrap().status(), 200);
        drop(h_cold2);
        let h_pb = Harness::new(&fresh_root.0).await;
        assert_eq!(h_pb.api.post("/api/session").send().await.unwrap().status(), 200);
        let f8_dec_get = decode_risu_save(&h_pb.api.get("/api/chat-content/F8Dec/0").header("x-chat-id", "dec-1").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(f8_dec_get["val"].as_f64(), Some(0.9007199254740993));
        assert_eq!(compute_chat_content_hash(&f8_dec_get), "v2:5162737d866efc69b7d19184f19fceff6f28a56139eb4f2f6328890d4f9d8b2a");
        let pb_dec = decode_risu_save(&h_pb.api.get("/api/chat-content/PB/0").header("x-chat-id", "proto-bin").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(pb_dec["scriptstate"]["__proto__"], "s1");
        assert_eq!(pb_dec["scriptstate"]["__proto_"], "s2");
        let pb_msgs: Vec<&str> = pb_dec["message"].as_array().unwrap().iter().filter_map(|m| m["data"].as_str()).collect();
        assert_eq!(pb_msgs, vec!["big", "delta-after-big"]);

        // Phase 14 Finding 9 + Finding 5 + Finding 10: Second collision X -> Y -> Z (1 slot), 409 archived pending GET, 500 corrupt GET, and pre-commit strip validation.
        json_response(
            h_pb.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "characters": [{ "chaId": "ColXYZ", "name": "ColXYZ", "chats": [chat("x0-xyz", "v1-xyz", "XYZ")] }] }), false).unwrap()),
            200,
        ).await;
        let arch_xyz = json_response(h_pb.api.post("/api/characters/ColXYZ/archive").json(&json!({})), 200).await;
        json_response(
            h_pb.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "Steal1", "name": "Steal1", "chats": [chat("x0-xyz", "s1", "S1")] }],
                    "nodeOnlyArchivedCharacters": [arch_xyz["stub"].clone()],
                }), false).unwrap()),
            200,
        ).await;
        let act_xyz1 = json_response(h_pb.api.post("/api/characters/ColXYZ/activate").json(&json!({})), 200).await;
        let id_y = act_xyz1["character"]["chats"][0]["id"].as_str().unwrap().to_string();
        assert_ne!(id_y, "x0-xyz");
        json_response(
            h_pb.api.post("/api/chat-content/ColXYZ/0").header("x-chat-id", &id_y).json(&chat(&id_y, "v2-under-Y", "XYZ")),
            200,
        ).await;
        json_response(
            h_pb.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [
                        { "chaId": "Steal1", "name": "Steal1", "chats": [chat("x0-xyz", "s1", "S1")] },
                        { "chaId": "Steal2", "name": "Steal2", "chats": [chat(&id_y, "s2", "S2")] },
                    ],
                    "nodeOnlyArchivedCharacters": [arch_xyz["stub"].clone()],
                }), false).unwrap()),
            200,
        ).await;
        drop(h_pb);

        let h_xyz = Harness::new(&fresh_root.0).await;
        assert_eq!(h_xyz.api.post("/api/session").send().await.unwrap().status(), 200);
        let arch_pending_get = h_xyz.api.get("/api/chat-content/ColXYZ/-1").header("x-chat-id", &id_y).send().await.unwrap();
        assert_eq!(arch_pending_get.status(), 409);
        assert_eq!(arch_pending_get.json::<Value>().await.unwrap()["code"], "CHAT_ARCHIVED_PENDING");
        let arch_char_get = h_xyz.api.get("/api/chat-content/ColXYZ/-1").header("x-chat-id", "not-an-unlisted-chat").send().await.unwrap();
        assert_eq!(arch_char_get.status(), 409);
        assert_eq!(arch_char_get.json::<Value>().await.unwrap()["code"], "CHARACTER_ARCHIVED");

        let act_xyz2 = json_response(h_xyz.api.post("/api/characters/ColXYZ/activate").json(&json!({})), 200).await;
        let chats2 = act_xyz2["character"]["chats"].as_array().unwrap();
        assert_eq!(chats2.len(), 1);
        let id_z = chats2[0]["id"].as_str().unwrap().to_string();
        assert_ne!(id_z, "x0-xyz");
        assert_ne!(id_z, id_y);
        let xyz_get2 = decode_risu_save(&h_xyz.api.get("/api/chat-content/ColXYZ/0").header("x-chat-id", &id_z).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(xyz_get2["message"][0]["data"], "v2-under-Y");

        json_response(
            h_xyz.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{
                        "chaId": "WrongV2Owner",
                        "name": "WV2",
                        "chats": [
                            chat("wrong-v2", "stale-root-copy-0", "OldRoot0"),
                            chat("listed-nomsg", "stale-root-copy-1", "OldRoot1"),
                            chat("listed-wrongid", "stale-root-copy-2", "OldRoot2"),
                        ],
                    }],
                }), false).unwrap()),
            200,
        ).await;
        {
            let db_lock = h_xyz.state.db.lock().unwrap();
            db_lock.kv_set(&unlisted_chat_body_key("CorruptOwner", "corrupt-chat"), b"{corrupt-json").unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("CorruptOwner", "corrupt-nomsg"),
                &serde_json::to_vec(&json!({ "id": "corrupt-nomsg", "name": "NoMsg" })).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("CorruptOwner", "corrupt-wrongid"),
                &serde_json::to_vec(&json!({ "id": "other-id", "name": "WrongId", "message": [] })).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("WrongV2Owner", "wrong-v2"),
                &serde_json::to_vec(&chat("wrong-v2", "forged-body", "Forged")).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("WrongV2Owner", "listed-nomsg"),
                &serde_json::to_vec(&json!({ "id": "listed-nomsg", "name": "ListedNoMsg" })).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                &unlisted_chat_body_key("WrongV2Owner", "listed-wrongid"),
                &serde_json::to_vec(&json!({ "id": "wrong-other-id", "name": "ListedWrongId", "message": [] })).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                "coldstorage/cold-bad-str",
                &encode_cold_storage_canonical_buffer(&json!({ "message": "not-an-array" })).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                "coldstorage/cold-bad-empty",
                &encode_cold_storage_canonical_buffer(&json!({})).unwrap(),
            ).unwrap();
            db_lock.kv_set(
                "coldstorage/cold-valid-key",
                &encode_cold_storage_canonical_buffer(&json!([{ "role": "user", "data": "cold-msg", "chatId": "cm-1" }])).unwrap(),
            ).unwrap();
            let mut markers: Vec<Value> = db_lock.kv_get(UNLISTED_CHAT_POSTS_KEY).unwrap()
                .and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            markers.push(json!({ "chaId": "CorruptOwner", "chatId": "corrupt-chat", "at": pocketrisu_server::chunk_store::now_ms(), "hash": "v2:abc" }));
            markers.push(json!({ "chaId": "CorruptOwner", "chatId": "corrupt-nomsg", "at": pocketrisu_server::chunk_store::now_ms() }));
            markers.push(json!({ "chaId": "CorruptOwner", "chatId": "corrupt-wrongid", "at": pocketrisu_server::chunk_store::now_ms() }));
            markers.push(json!({ "chaId": "WrongV2Owner", "chatId": "wrong-v2", "at": pocketrisu_server::chunk_store::now_ms(), "hash": "v2:0000000000000000000000000000000000000000000000000000000000000000" }));
            markers.push(json!({ "chaId": "WrongV2Owner", "chatId": "listed-nomsg", "at": pocketrisu_server::chunk_store::now_ms() }));
            markers.push(json!({ "chaId": "WrongV2Owner", "chatId": "listed-wrongid", "at": pocketrisu_server::chunk_store::now_ms() }));
            db_lock.kv_set(UNLISTED_CHAT_POSTS_KEY, &serde_json::to_vec(&markers).unwrap()).unwrap();
        }
        drop(h_xyz);
        let h_final = Harness::new(&fresh_root.0).await;
        assert_eq!(h_final.api.post("/api/session").send().await.unwrap().status(), 200);
        assert_eq!(
            h_final.api.get("/api/chat-content/CorruptOwner/-1").header("x-chat-id", "corrupt-chat").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/CorruptOwner/-1").header("x-chat-id", "corrupt-nomsg").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/CorruptOwner/-1").header("x-chat-id", "corrupt-wrongid").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/0").header("x-chat-id", "wrong-v2").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/0").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/1").header("x-chat-id", "listed-nomsg").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/1").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/2").header("x-chat-id", "listed-wrongid").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/WrongV2Owner/2").send().await.unwrap().status(),
            500
        );

        // Phase 16 Blocker 3 & 4: Malformed cold bodies fail 500, and rejected delta on unlisted cold chat leaves GET 200 intact.
        json_response(
            h_final.api.post("/api/chat-content/BadColdOwner/0")
                .header("x-chat-id", "bad-cold-str")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&chat("bad-cold-str", &format!("{COLD_STORAGE_HEADER}cold-bad-str"), "ColdBadStr"), false).unwrap()),
            200,
        ).await;
        json_response(
            h_final.api.post("/api/chat-content/BadColdOwner/1")
                .header("x-chat-id", "bad-cold-empty")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&chat("bad-cold-empty", &format!("{COLD_STORAGE_HEADER}cold-bad-empty"), "ColdBadEmpty"), false).unwrap()),
            200,
        ).await;
        assert_eq!(
            h_final.api.get("/api/chat-content/BadColdOwner/0").header("x-chat-id", "bad-cold-str").send().await.unwrap().status(),
            500
        );
        assert_eq!(
            h_final.api.get("/api/chat-content/BadColdOwner/1").header("x-chat-id", "bad-cold-empty").send().await.unwrap().status(),
            500
        );

        json_response(
            h_final.api.post("/api/chat-content/ColdDeltaOwner/0")
                .header("x-chat-id", "cold-delta-chat")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&chat("cold-delta-chat", &format!("{COLD_STORAGE_HEADER}cold-valid-key"), "ColdDelta"), false).unwrap()),
            200,
        ).await;
        let stale_cold_delta = json_response(
            h_final.api.post("/api/chat-content/ColdDeltaOwner/0")
                .header("x-chat-id", "cold-delta-chat")
                .header("x-chat-base-count", "0")
                .header("x-chat-base-fp", &prefix_fingerprint(&[], 0))
                .header("x-chat-base-total-count", "99")
                .header("x-chat-base-total-fp", "stale-fp")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({ "id": "cold-delta-chat", "name": "ColdDelta", "note": "", "localLore": [], "message": [] }), false).unwrap()),
            409,
        ).await;
        assert_eq!(stale_cold_delta["code"], "CHAT_DELTA_BASE_MISMATCH");
        let valid_cold_get = h_final.api.get("/api/chat-content/ColdDeltaOwner/0").header("x-chat-id", "cold-delta-chat").send().await.unwrap();
        assert_eq!(valid_cold_get.status(), 200);
        let valid_cold_body = decode_risu_save(&valid_cold_get.bytes().await.unwrap()).unwrap();
        assert_eq!(valid_cold_body["message"][0]["data"], "cold-msg");

        json_response(
            h_final.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "Coherent", "name": "Coherent", "chats": [chat("coh-1", "keep-me", "C")] }],
                    "modules": [{ "id": "mod-a", "name": "ModA", "assets": [["a1", "assets/a1.png", "png"]] }],
                }), false).unwrap()),
            200,
        ).await;
        let orig_desc_a = json_response(h_final.api.get("/api/asset-manifests/owner/module/mod-a"), 200).await;
        let orig_id_a = orig_desc_a["id"].as_str().unwrap().to_string();
        let orig_page_a = json_response(h_final.api.get(&format!("/api/asset-manifests/{orig_id_a}")), 200).await;
        assert_eq!(orig_page_a["items"][0][0], "a1");

        let bad_strip_res = h_final.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
            .body(encode_risu_save_legacy(&json!({
                "characters": [{ "chaId": "ShouldNotLand", "name": "Bad", "chats": [] }],
                "modules": [
                    { "id": "mod-a", "name": "ModA", "assets": [["a2", "assets/a2.png", "png"]] },
                    { "id": "bad-mod", "name": "BadMod", "assets": [["only-one"]] },
                ],
            }), false).unwrap())
            .send().await.unwrap();
        assert_eq!(bad_strip_res.status(), 500);
        assert_eq!(json_response(h_final.api.get("/api/asset-manifests/owner/module/mod-a"), 200).await["id"], orig_id_a);
        assert_eq!(json_response(h_final.api.get(&format!("/api/asset-manifests/{orig_id_a}")), 200).await["items"][0][0], "a1");

        {
            let db_lock = h_final.state.db.lock().unwrap();
            db_lock.conn().execute_batch("
                CREATE TRIGGER trg_fail_root_ins BEFORE INSERT ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'inject-root-tx-fail'); END;
                CREATE TRIGGER trg_fail_root_upd BEFORE UPDATE ON kv WHEN NEW.key = 'database/database.bin' BEGIN SELECT RAISE(ABORT, 'inject-root-tx-fail'); END;
            ").unwrap();
        }
        let tx_fail_res = h_final.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
            .body(encode_risu_save_legacy(&json!({
                "characters": [{ "chaId": "ShouldNotLandTx", "name": "BadTx", "chats": [] }],
                "modules": [{ "id": "mod-a", "name": "ModA", "assets": [["a3", "assets/a3.png", "png"]] }],
            }), false).unwrap())
            .send().await.unwrap();
        assert_eq!(tx_fail_res.status(), 500);
        {
            let db_lock = h_final.state.db.lock().unwrap();
            db_lock.conn().execute_batch("DROP TRIGGER IF EXISTS trg_fail_root_ins; DROP TRIGGER IF EXISTS trg_fail_root_upd;").unwrap();
        }
        assert_eq!(json_response(h_final.api.get("/api/asset-manifests/owner/module/mod-a"), 200).await["id"], orig_id_a);
        assert_eq!(json_response(h_final.api.get(&format!("/api/asset-manifests/{orig_id_a}")), 200).await["items"][0][0], "a1");

        let coherent_warm = decode_risu_save(&h_final.api.get("/api/read").header("file-path", &db_path).send().await.unwrap().bytes().await.unwrap()).unwrap();
        let warm_ids: Vec<String> = coherent_warm["characters"].as_array().unwrap().iter().map(|c| c["chaId"].as_str().unwrap().to_string()).collect();
        assert_eq!(warm_ids, vec!["Coherent".to_string()]);

        // Phase 15 Finding 5: Empty chat-level ID on full /api/write gets UUID before stubbing & matches cold reads.
        json_response(
            h_final.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "EmptyChatIdOwner", "name": "E", "chats": [{ "name": "NoChatId", "message": [{ "role": "user", "data": "legacy-body", "chatId": "m1" }] }] }],
                }), false).unwrap()),
            200,
        ).await;
        let warm_empty_id_db = decode_risu_save(&h_final.api.get("/api/read").header("file-path", &db_path).send().await.unwrap().bytes().await.unwrap()).unwrap();
        let id_warm = warm_empty_id_db["characters"][0]["chats"][0]["id"].as_str().unwrap().to_string();
        assert!(!id_warm.is_empty());
        let empty_id_body_warm = decode_risu_save(&h_final.api.get("/api/chat-content/EmptyChatIdOwner/0").header("x-chat-id", &id_warm).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(empty_id_body_warm["message"][0]["data"], "legacy-body");
        drop(h_final);
        let h_cold_check = Harness::new(&fresh_root.0).await;
        assert_eq!(h_cold_check.api.post("/api/session").send().await.unwrap().status(), 200);
        let cold_empty_id_db = decode_risu_save(&h_cold_check.api.get("/api/read").header("file-path", &db_path).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(cold_empty_id_db["characters"][0]["chats"][0]["id"], id_warm);
        let empty_id_body_cold = decode_risu_save(&h_cold_check.api.get("/api/chat-content/EmptyChatIdOwner/0").header("x-chat-id", &id_warm).send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(empty_id_body_cold["message"][0]["data"], "legacy-body");

        // Phase 16 Blocker 5: Deleted root metadata (explicit null stub fields) persists across root save & cold reload while omitted legacy stub keys preserve server values.
        json_response(
            h_cold_check.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{
                        "chaId": "MetaDelOwner",
                        "name": "MetaDel",
                        "chatFolders": [{ "id": "F-old", "name": "FOld" }, { "id": "F-keep", "name": "FKeep" }],
                        "chats": [
                            { "id": "c-clear", "name": "Initial", "folderId": "F-old", "modules": ["m-old"], "lastDate": 1111, "message": [{ "role": "user", "data": "keep-body", "chatId": "km-1" }] },
                            { "id": "c-legacy", "name": "Legacy", "folderId": "F-keep", "modules": ["m-keep"], "lastDate": 1111, "message": [{ "role": "user", "data": "legacy-body", "chatId": "lm-1" }] },
                        ],
                    }],
                }), false).unwrap()),
            200,
        ).await;
        json_response(
            h_cold_check.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{
                        "chaId": "MetaDelOwner",
                        "name": "MetaDel",
                        "chatFolders": [{ "id": "F-old", "name": "FOld" }, { "id": "F-keep", "name": "FKeep" }],
                        "chats": [
                            { "id": "c-clear", "name": "Cleared", "_stub": true, "folderId": null, "modules": null, "lastDate": null },
                            { "id": "c-legacy", "name": "Legacy", "_stub": true },
                        ],
                    }],
                }), false).unwrap()),
            200,
        ).await;
        drop(h_cold_check);
        let h_meta_cold = Harness::new(&fresh_root.0).await;
        assert_eq!(h_meta_cold.api.post("/api/session").send().await.unwrap().status(), 200);
        let cold_meta_db = decode_risu_save(&h_meta_cold.api.get("/api/read").header("file-path", &db_path).send().await.unwrap().bytes().await.unwrap()).unwrap();
        let cold_stubs = cold_meta_db["characters"][0]["chats"].as_array().unwrap();
        assert_eq!(cold_stubs[0]["name"], "Cleared");
        assert_eq!(cold_stubs[0].get("folderId"), Some(&Value::Null));
        assert_eq!(cold_stubs[0].get("modules"), Some(&Value::Null));
        assert_eq!(cold_stubs[0].get("lastDate"), Some(&Value::Null));
        assert_eq!(cold_stubs[1]["folderId"], "F-keep");
        assert_eq!(cold_stubs[1]["modules"], json!(["m-keep"]));
        assert_eq!(cold_stubs[1]["lastDate"], 1111);
        let cold_cleared_body = decode_risu_save(&h_meta_cold.api.get("/api/chat-content/MetaDelOwner/0").header("x-chat-id", "c-clear").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(cold_cleared_body.get("folderId"), Some(&Value::Null));
        assert_eq!(cold_cleared_body.get("modules"), Some(&Value::Null));
        assert_eq!(cold_cleared_body.get("lastDate"), Some(&Value::Null));
        assert_eq!(cold_cleared_body["message"][0]["data"], "keep-body");
        let cold_legacy_body = decode_risu_save(&h_meta_cold.api.get("/api/chat-content/MetaDelOwner/1").header("x-chat-id", "c-legacy").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(cold_legacy_body["folderId"], "F-keep");
        assert_eq!(cold_legacy_body["modules"], json!(["m-keep"]));
        assert_eq!(cold_legacy_body["lastDate"], 1111);

        // Phase 18 Finding 2: HTTP metadata-only CAS (`x-chat-server-meta-fp` / `x-chat-base-meta-fp`).
        json_response(
            h_meta_cold.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{ "chaId": "MetaCasOwner", "name": "MC", "chats": [chat("mc-1", "m0-body", "MC")] }],
                }), false).unwrap()),
            200,
        ).await;
        let meta_get0 = h_meta_cold.api.get("/api/chat-content/MetaCasOwner/0").header("x-chat-id", "mc-1").send().await.unwrap();
        assert_eq!(meta_get0.status(), 200);
        let meta_fp0 = meta_get0.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap().to_string();
        assert!(!meta_fp0.is_empty());
        let decoded_meta0 = decode_risu_save(&meta_get0.bytes().await.unwrap()).unwrap();
        let msg0 = decoded_meta0["message"].as_array().unwrap().clone();
        let fp0 = prefix_fingerprint(&message_fingerprints(&msg0), 1);

        let mut b_body = decoded_meta0.as_object().unwrap().clone();
        b_body.insert("note".to_string(), json!("B-note"));
        b_body.insert("bookmarks".to_string(), json!(["m0"]));
        b_body.insert("bookmarkNames".to_string(), json!({ "m0": "B-fav" }));
        b_body.insert("hypaV3Data".to_string(), json!({ "summaries": [{ "text": "B-sum", "chatMemos": ["m0"], "isImportant": false }] }));
        b_body.insert("message".to_string(), json!([]));
        json_response(
            h_meta_cold.api.post("/api/chat-content/MetaCasOwner/0")
                .header("x-chat-id", "mc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &fp0)
                .header("x-chat-base-meta-fp", &meta_fp0)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(b_body.clone()), false).unwrap()),
            200,
        ).await;

        let meta_get1 = h_meta_cold.api.get("/api/chat-content/MetaCasOwner/0").header("x-chat-id", "mc-1").send().await.unwrap();
        assert_eq!(meta_get1.status(), 200);
        let meta_fp1 = meta_get1.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap().to_string();
        assert!(!meta_fp1.is_empty());
        assert_ne!(meta_fp1, meta_fp0);

        let mut stale_a_body = decoded_meta0.as_object().unwrap().clone();
        stale_a_body.insert("message".to_string(), json!([{ "role": "user", "data": "R_A", "chatId": "ra-cas" }]));
        let stale_append_res = json_response(
            h_meta_cold.api.post("/api/chat-content/MetaCasOwner/0")
                .header("x-chat-id", "mc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &fp0)
                .header("x-chat-base-meta-fp", &meta_fp0)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(stale_a_body.clone()), false).unwrap()),
            409,
        ).await;
        assert_eq!(stale_append_res["code"], "CHAT_DELTA_BASE_MISMATCH");

        let empty_meta_res = json_response(
            h_meta_cold.api.post("/api/chat-content/MetaCasOwner/0")
                .header("x-chat-id", "mc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &fp0)
                .header("x-chat-base-meta-fp", "")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(stale_a_body), false).unwrap()),
            409,
        ).await;
        assert_eq!(empty_meta_res["code"], "CHAT_DELTA_BASE_MISMATCH");

        let mut merged_a_body = b_body;
        merged_a_body.insert("message".to_string(), json!([{ "role": "user", "data": "R_A", "chatId": "ra-cas" }]));
        json_response(
            h_meta_cold.api.post("/api/chat-content/MetaCasOwner/0")
                .header("x-chat-id", "mc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &fp0)
                .header("x-chat-base-meta-fp", &meta_fp1)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(merged_a_body), false).unwrap()),
            200,
        ).await;
        let final_meta_body = decode_risu_save(&h_meta_cold.api.get("/api/chat-content/MetaCasOwner/0").header("x-chat-id", "mc-1").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(final_meta_body["message"][0]["data"], "m0-body");
        assert_eq!(final_meta_body["message"][1]["data"], "R_A");
        assert_eq!(final_meta_body["note"], "B-note");
        assert_eq!(final_meta_body["bookmarks"], json!(["m0"]));
        assert_eq!(final_meta_body["bookmarkNames"], json!({ "m0": "B-fav" }));
        assert_eq!(final_meta_body["hypaV3Data"]["summaries"][0]["chatMemos"], json!(["m0"]));

        // Phase 19 Finding 5: Omitted folderId/modules vs explicit null changes x-chat-server-meta-fp and blocks stale append (409).
        json_response(
            h_meta_cold.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&json!({
                    "characters": [{
                        "chaId": "NullMetaCasOwner",
                        "name": "NMC",
                        "chats": [{ "id": "nmc-1", "name": "NMC", "note": "", "localLore": [], "message": [{ "role": "user", "data": "nm0", "chatId": "nm0" }] }],
                    }],
                }), false).unwrap()),
            200,
        ).await;
        let null_get0 = h_meta_cold.api.get("/api/chat-content/NullMetaCasOwner/0").header("x-chat-id", "nmc-1").send().await.unwrap();
        assert_eq!(null_get0.status(), 200);
        let null_meta_fp0 = null_get0.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap().to_string();
        let decoded_null0 = decode_risu_save(&null_get0.bytes().await.unwrap()).unwrap();
        let null_fp0 = prefix_fingerprint(&message_fingerprints(decoded_null0["message"].as_array().unwrap()), 1);

        let mut null_clear_body = decoded_null0.as_object().unwrap().clone();
        null_clear_body.insert("folderId".to_string(), Value::Null);
        null_clear_body.insert("modules".to_string(), Value::Null);
        null_clear_body.insert("message".to_string(), json!([]));
        json_response(
            h_meta_cold.api.post("/api/chat-content/NullMetaCasOwner/0")
                .header("x-chat-id", "nmc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &null_fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &null_fp0)
                .header("x-chat-base-meta-fp", &null_meta_fp0)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(null_clear_body), false).unwrap()),
            200,
        ).await;
        let null_get1 = h_meta_cold.api.get("/api/chat-content/NullMetaCasOwner/0").header("x-chat-id", "nmc-1").send().await.unwrap();
        assert_eq!(null_get1.status(), 200);
        let null_meta_fp1 = null_get1.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap().to_string();
        assert_ne!(null_meta_fp1, null_meta_fp0);

        let mut stale_null_body = decoded_null0.as_object().unwrap().clone();
        stale_null_body.insert("message".to_string(), json!([{ "role": "user", "data": "R_stale", "chatId": "ra-null" }]));
        let stale_null_res = json_response(
            h_meta_cold.api.post("/api/chat-content/NullMetaCasOwner/0")
                .header("x-chat-id", "nmc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &null_fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &null_fp0)
                .header("x-chat-base-meta-fp", &null_meta_fp0)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(stale_null_body), false).unwrap()),
            409,
        ).await;
        assert_eq!(stale_null_res["code"], "CHAT_DELTA_BASE_MISMATCH");

        let mut merged_null_body = decoded_null0.as_object().unwrap().clone();
        merged_null_body.insert("folderId".to_string(), Value::Null);
        merged_null_body.insert("modules".to_string(), Value::Null);
        merged_null_body.insert("message".to_string(), json!([{ "role": "user", "data": "R_null", "chatId": "ra-null" }]));
        json_response(
            h_meta_cold.api.post("/api/chat-content/NullMetaCasOwner/0")
                .header("x-chat-id", "nmc-1")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &null_fp0)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &null_fp0)
                .header("x-chat-base-meta-fp", &null_meta_fp1)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&Value::Object(merged_null_body), false).unwrap()),
            200,
        ).await;
        let final_null_body = decode_risu_save(&h_meta_cold.api.get("/api/chat-content/NullMetaCasOwner/0").header("x-chat-id", "nmc-1").send().await.unwrap().bytes().await.unwrap()).unwrap();
        assert_eq!(final_null_body.get("folderId"), Some(&Value::Null));
        assert_eq!(final_null_body.get("modules"), Some(&Value::Null));
        assert_eq!(final_null_body["message"][0]["data"], "nm0");
        assert_eq!(final_null_body["message"][1]["data"], "R_null");

        // Phase 19 Finding 6: MessagePack binary extension metadata produces exact shared x-chat-server-meta-fp across JS, Node and Rust.
        let bin_msgpack_chat = rmpv::Value::Map(vec![
            (rmpv::Value::String("id".into()), rmpv::Value::String("bin-http".into())),
            (rmpv::Value::String("name".into()), rmpv::Value::String("MC".into())),
            (rmpv::Value::String("note".into()), rmpv::Value::String("".into())),
            (rmpv::Value::String("localLore".into()), rmpv::Value::Array(vec![])),
            (rmpv::Value::String("customBytes".into()), rmpv::Value::Binary(vec![0, 255])),
            (
                rmpv::Value::String("longBytes".into()),
                rmpv::Value::Binary(vec![10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21]),
            ),
            (rmpv::Value::String("emptyBytes".into()), rmpv::Value::Binary(vec![])),
            (rmpv::Value::String("folderId".into()), rmpv::Value::Nil),
            (
                rmpv::Value::String("message".into()),
                rmpv::Value::Array(vec![rmpv::Value::Map(vec![
                    (rmpv::Value::String("role".into()), rmpv::Value::String("user".into())),
                    (rmpv::Value::String("data".into()), rmpv::Value::String("bin-body".into())),
                    (rmpv::Value::String("chatId".into()), rmpv::Value::String("b0".into())),
                ])]),
            ),
        ]);
        let bin_db_msgpack = rmpv::Value::Map(vec![(
            rmpv::Value::String("characters".into()),
            rmpv::Value::Array(vec![rmpv::Value::Map(vec![
                (rmpv::Value::String("chaId".into()), rmpv::Value::String("BinMetaOwner".into())),
                (rmpv::Value::String("name".into()), rmpv::Value::String("BM".into())),
                (rmpv::Value::String("chats".into()), rmpv::Value::Array(vec![bin_msgpack_chat])),
            ])]),
        )]);
        let mut bin_write_bytes = MAGIC_HEADER.to_vec();
        rmpv::encode::write_value(&mut bin_write_bytes, &bin_db_msgpack).unwrap();
        json_response(
            h_meta_cold.api.post("/api/write").header("file-path", &db_path).header("content-type", "application/octet-stream")
                .body(bin_write_bytes),
            200,
        ).await;
        let bin_get0 = h_meta_cold.api.get("/api/chat-content/BinMetaOwner/0").header("x-chat-id", "bin-http").send().await.unwrap();
        assert_eq!(bin_get0.status(), 200);
        assert_eq!(
            bin_get0.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap(),
            "ea18ed17fb51c5a9"
        );
        let decoded_bin0 = decode_risu_save(&bin_get0.bytes().await.unwrap()).unwrap();
        assert_eq!(chat_metadata_fingerprint(&decoded_bin0), "ea18ed17fb51c5a9");
        let bin_msg_fp = prefix_fingerprint(&message_fingerprints(decoded_bin0["message"].as_array().unwrap()), 1);

        let bin_append_msgpack = rmpv::Value::Map(vec![
            (rmpv::Value::String("id".into()), rmpv::Value::String("bin-http".into())),
            (rmpv::Value::String("name".into()), rmpv::Value::String("MC".into())),
            (rmpv::Value::String("note".into()), rmpv::Value::String("".into())),
            (rmpv::Value::String("localLore".into()), rmpv::Value::Array(vec![])),
            (rmpv::Value::String("customBytes".into()), rmpv::Value::Binary(vec![0, 255])),
            (
                rmpv::Value::String("longBytes".into()),
                rmpv::Value::Binary(vec![10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21]),
            ),
            (rmpv::Value::String("emptyBytes".into()), rmpv::Value::Binary(vec![])),
            (rmpv::Value::String("folderId".into()), rmpv::Value::Nil),
            (
                rmpv::Value::String("message".into()),
                rmpv::Value::Array(vec![rmpv::Value::Map(vec![
                    (rmpv::Value::String("role".into()), rmpv::Value::String("user".into())),
                    (rmpv::Value::String("data".into()), rmpv::Value::String("bin-reply".into())),
                    (rmpv::Value::String("chatId".into()), rmpv::Value::String("b1".into())),
                ])]),
            ),
        ]);
        let mut bin_post_bytes = MAGIC_HEADER.to_vec();
        rmpv::encode::write_value(&mut bin_post_bytes, &bin_append_msgpack).unwrap();
        json_response(
            h_meta_cold.api.post("/api/chat-content/BinMetaOwner/0")
                .header("x-chat-id", "bin-http")
                .header("x-chat-base-count", "1")
                .header("x-chat-base-fp", &bin_msg_fp)
                .header("x-chat-base-total-count", "1")
                .header("x-chat-base-total-fp", &bin_msg_fp)
                .header("x-chat-base-meta-fp", "ea18ed17fb51c5a9")
                .header("content-type", "application/octet-stream")
                .body(bin_post_bytes),
            200,
        ).await;
        let bin_get1 = h_meta_cold.api.get("/api/chat-content/BinMetaOwner/0").header("x-chat-id", "bin-http").send().await.unwrap();
        assert_eq!(bin_get1.status(), 200);
        assert_eq!(
            bin_get1.headers().get("x-chat-server-meta-fp").unwrap().to_str().unwrap(),
            "ea18ed17fb51c5a9"
        );
    });
}

#[test]
fn backend_hardening_f01_through_f10() {
    exercise(|mut h| async move {
        let api = h.api.clone();
        let db_path = hex::encode(DB_BLOB_KEY);

        // Seed initial database with character Alice.
        let seed_db = json!({
            "characters": [{
                "chaId": "alice-1",
                "name": "Alice",
                "chats": [{
                    "id": "c-1",
                    "name": "Chat 1",
                    "message": [{ "role": "user", "data": "hello alice", "chatId": "m-1" }]
                }]
            }],
            "apiType": "openai"
        });
        let write0 = json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&seed_db, false).unwrap()),
            200,
        )
        .await;
        let etag0 = write0["etag"].as_str().unwrap().to_string();

        // F-01: Truncated RisuSave blob & non-object root must fail closed with HTTP 500
        // and leave live DB completely intact.
        let mut truncated = MAGIC_HEADER.to_vec();
        truncated.extend_from_slice(&[0xde, 0x00, 0x10]);
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("x-if-match", &etag0)
                .header("content-type", "application/octet-stream")
                .body(truncated),
            500,
        )
        .await;
        // Valid msgpack encoding non-object integer 65 must also fail closed with 500.
        let mut non_obj = MAGIC_HEADER.to_vec();
        non_obj.push(0x41); // fixint 65
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("x-if-match", &etag0)
                .header("content-type", "application/octet-stream")
                .body(non_obj),
            500,
        )
        .await;
        // Top-level MessagePack bin ([0xc4, 0x03, 0x01, 0x02, 0x03]) must fail closed on POST /api/write (500)
        // AND POST /api/chat-content (400), alongside non-object JSON/msgpack chat bodies.
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("x-if-match", &etag0)
                .header("content-type", "application/octet-stream")
                .body(vec![0xc4, 0x03, 0x01, 0x02, 0x03]),
            500,
        )
        .await;
        for bad_chat_body in [
            vec![0xc4, 0x03, 0x01, 0x02, 0x03],
            vec![0xc1],
            vec![0x81, 0xa1, b'a', 0xc1],
        ] {
            json_response(
                api.post("/api/chat-content/alice-1/0")
                    .header("x-chat-id", "c-1")
                    .header("content-type", "application/octet-stream")
                    .body(bad_chat_body),
                400,
            )
            .await;
        }
        for bad_json in ["123", "[1,2,3]", "\"str\""] {
            json_response(
                api.post("/api/chat-content/alice-1/0")
                    .header("x-chat-id", "c-1")
                    .header("content-type", "application/json")
                    .body(bad_json.to_string()),
                400,
            )
            .await;
        }
        let read_after_f01 = api.get("/api/read").header("file-path", &db_path).send().await.unwrap();
        assert_eq!(read_after_f01.status(), 200);
        let decoded_f01 = decode_risu_save(&read_after_f01.bytes().await.unwrap()).unwrap();
        assert_eq!(decoded_f01["characters"][0]["chaId"], "alice-1");
        let chat_after_f01 = decode_risu_save(
            &api.get("/api/chat-content/alice-1/0")
                .header("x-chat-id", "c-1")
                .send()
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(chat_after_f01["message"][0]["data"], "hello alice");

        // F-02: import_in_progress = true returns 409 Conflict across all 10 guarded routes.
        {
            h.state.cache.lock().unwrap().import_in_progress = true;
        }
        json_response(api.post("/api/db/assets/purge-orphans"), 409).await;
        json_response(
            api.post("/api/db/assets/auto-sweep")
                .header("content-type", "application/json")
                .body(r#"{"assets":true}"#),
            409,
        )
        .await;
        json_response(api.post("/api/db/wal-checkpoint"), 409).await;
        json_response(api.post("/api/db/optimize"), 409).await;
        json_response(
            api.client
                .patch(format!("{}/api/asset-manifests/owner/character/alice-1", api.base))
                .header("risu-auth", &api.token)
                .header("x-session-id", "test")
                .json(&json!({ "operations": [] })),
            409,
        )
        .await;
        json_response(api.post("/api/characters/alice-1/archive").json(&json!({})), 409).await;
        json_response(
            api.post("/api/characters/archive-batch")
                .json(&json!({ "chaIds": ["alice-1"] })),
            409,
        )
        .await;
        json_response(api.post("/api/characters/alice-1/activate").json(&json!({})), 409).await;
        json_response(
            api.client
                .delete(format!("{}/api/characters/alice-1/archive", api.base))
                .header("risu-auth", &api.token)
                .header("x-session-id", "test"),
            409,
        )
        .await;
        json_response(api.post("/api/db/archive/purge-orphans"), 409).await;
        {
            h.state.cache.lock().unwrap().import_in_progress = false;
        }

        // F-03: ModelJobsManager must NOT follow HTTP redirects (Policy::none()),
        // preventing SSRF and cross-origin x-api-key / x-goog-api-key leaks.
        let target_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = Arc::clone(&target_hits);
        let (secret_url, secret_srv) = serve(Router::new().route(
            "/secret",
            post(move || {
                let c = Arc::clone(&hits_clone);
                async move {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    "LEAKED_BODY"
                }
            }),
        ))
        .await;
        let redirect_dest = format!("{secret_url}/secret");
        let (redir_url, redir_srv) = serve(Router::new().route(
            "/redir",
            post(move || {
                let dest = redirect_dest.clone();
                async move {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [("location", dest)],
                        "redirecting",
                    )
                }
            }),
        ))
        .await;
        let redir_job = json_response(
            api.post(JOBS).json(&json!({
                "chatId": "chat-redir",
                "ownerCharId": "char-redir",
                "generationId": "gen-redir",
                "kind": "main",
                "streaming": true,
                "model": "test-model",
                "modelLabel": "redir",
                "inputTokens": 1,
                "outputTokens": 1,
                "maxContext": 100,
                "method": "POST",
                "targetUrl": format!("{redir_url}/redir"),
                "headers": {
                    "x-api-key": "sk-secret",
                    "x-goog-api-key": "goog-secret"
                },
                "body": "{}"
            })),
            200,
        )
        .await["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let redir_row = api.until(&redir_job, |j| j["status"] != "running").await;
        assert_eq!(redir_row["status"], "done");
        assert_eq!(redir_row["upstreamStatus"], 307);
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let redir_body = api.reader(&redir_job).await.text().await.unwrap();
        assert_eq!(redir_body, "redirecting");
        redir_srv.abort();
        secret_srv.abort();

        // F-04: Per-chunk idle timeout: 5 chunks spaced 200ms (~1.0s total > 600ms wall-clock)
        // must succeed, whereas an idle stall > 600ms must fail with timeout message.
        let (slow_url, slow_srv) = serve(
            Router::new()
                .route(
                    "/steady",
                    post(|| async {
                        let body = stream::unfold(0u8, |i| async move {
                            if i >= 5 {
                                return None;
                            }
                            sleep(Duration::from_millis(200)).await;
                            Some((Ok::<_, std::io::Error>(Bytes::from(format!("chunk-{i}\n"))), i + 1))
                        });
                        ([("content-type", "text/event-stream")], Body::from_stream(body))
                    }),
                )
                .route(
                    "/stall",
                    post(|| async {
                        let body = stream::unfold(0u8, |i| async move {
                            if i == 0 {
                                Some((Ok::<_, std::io::Error>(Bytes::from("first\n")), 1))
                            } else {
                                sleep(Duration::from_millis(1200)).await;
                                None
                            }
                        });
                        ([("content-type", "text/event-stream")], Body::from_stream(body))
                    }),
                ),
        )
        .await;
        let steady_job = json_response(
            api.post(JOBS).json(&json!({
                "chatId": "chat-steady",
                "ownerCharId": "char-steady",
                "generationId": "gen-steady",
                "kind": "main",
                "streaming": true,
                "model": "m",
                "modelLabel": "steady",
                "inputTokens": 1,
                "outputTokens": 1,
                "maxContext": 100,
                "method": "POST",
                "targetUrl": format!("{slow_url}/steady"),
                "timeoutMs": 600,
                "body": "{}"
            })),
            200,
        )
        .await["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let steady_row = api.until(&steady_job, |j| j["status"] != "running").await;
        assert_eq!(steady_row["status"], "done");
        let steady_body = api.reader(&steady_job).await.text().await.unwrap();
        assert_eq!(steady_body, "chunk-0\nchunk-1\nchunk-2\nchunk-3\nchunk-4\n");

        let stall_job = json_response(
            api.post(JOBS).json(&json!({
                "chatId": "chat-stall",
                "ownerCharId": "char-stall",
                "generationId": "gen-stall",
                "kind": "main",
                "streaming": true,
                "model": "m",
                "modelLabel": "stall",
                "inputTokens": 1,
                "outputTokens": 1,
                "maxContext": 100,
                "method": "POST",
                "targetUrl": format!("{slow_url}/stall"),
                "timeoutMs": 500,
                "body": "{}"
            })),
            200,
        )
        .await["jobId"]
            .as_str()
            .unwrap()
            .to_string();
        let stall_row = api.until(&stall_job, |j| j["status"] != "running").await;
        assert_eq!(stall_row["status"], "failed");
        assert_eq!(stall_row["error"], "Upstream request timed out after 500ms");
        slow_srv.abort();

        // F-09: Missing journal file on completed job returns 200 with full x-model-job-* headers and empty body.
        let journal_file = h
            .state
            .save_dir
            .join("model-jobs")
            .join(format!("{steady_job}.journal"));
        fs::remove_file(&journal_file).unwrap();
        let missing_stream = api
            .get(&format!("{JOBS}/{steady_job}/stream"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing_stream.status(), 200);
        assert_eq!(missing_stream.headers()["x-model-job-id"], steady_job.as_str());
        assert_eq!(missing_stream.headers()["x-model-job-status"], "done");
        assert_eq!(missing_stream.headers()["x-model-job-upstream-status"], "200");
        assert_eq!(missing_stream.text().await.unwrap(), "");

        // F-05: POST /api/assets/bulk-write accepts unpadded, multiline, and standard base64,
        // and rejects invalid base64 with HTTP 400.
        json_response(
            api.post("/api/assets/bulk-write").json(&json!([
                { "key": "assets/unpadded.bin", "value": "SGVsbG8" },
                { "key": "assets/multiline.bin", "value": "SGVs\r\nbG8=" },
                { "key": "assets/padded.bin", "value": "SGVsbG8=" }
            ])),
            200,
        )
        .await;
        for k in ["assets/unpadded.bin", "assets/multiline.bin", "assets/padded.bin"] {
            let r = api
                .get("/api/read")
                .header("file-path", hex::encode(k))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.bytes().await.unwrap().as_ref(), b"Hello", "key {k}");
        }
        json_response(
            api.post("/api/assets/bulk-write")
                .json(&json!([{ "key": "assets/bad.bin", "value": "!!!not-base64!!!" }])),
            400,
        )
        .await;

        // F-08: POST /api/patch failing inside apply_plugin_kv_ops must return 500
        // and leave db_cache and patch_hash_cache completely unmutated.
        let read_before_f08 = api.get("/api/read").header("file-path", &db_path).send().await.unwrap();
        let etag_before_f08 = read_before_f08
            .headers()
            .get("x-db-etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let doc_before_f08 = decode_risu_save(&read_before_f08.bytes().await.unwrap()).unwrap();
        let expected_hash_f08 = format!(
            "{:x}",
            h.state
                .cache
                .lock()
                .unwrap()
                .patch_hash_cache
                .hash(&doc_before_f08)
        );
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "CREATE TRIGGER fail_plugin_kv_test BEFORE INSERT ON kv
                     WHEN NEW.key LIKE 'plugin-storage/%'
                     BEGIN SELECT RAISE(ABORT, 'injected plugin kv fail'); END;",
                )
                .unwrap();
        }
        json_response(
            api.post("/api/patch")
                .header("file-path", &db_path)
                .json(&json!({
                    "expectedHash": expected_hash_f08,
                    "patch": [
                        { "op": "replace", "path": "/apiType", "value": "mutated-should-rollback" },
                        { "op": "add", "path": "/pluginCustomStorage/testPlugin", "value": { "k": "v" } }
                    ]
                })),
            500,
        )
        .await;
        {
            let db = h.state.db.lock().unwrap();
            db.conn().execute_batch("DROP TRIGGER fail_plugin_kv_test;").unwrap();
        }
        let read_after_f08 = api.get("/api/read").header("file-path", &db_path).send().await.unwrap();
        assert_eq!(
            read_after_f08.headers().get("x-db-etag").unwrap().to_str().unwrap(),
            etag_before_f08
        );
        let doc_after_f08 = decode_risu_save(&read_after_f08.bytes().await.unwrap()).unwrap();
        assert_eq!(doc_after_f08["apiType"], "openai");

        // F-10: Post-commit backup rotation failure on POST /api/write must still return 200
        // with the committed ETag and persisted DB.
        {
            let db = h.state.db.lock().unwrap();
            db.conn()
                .execute_batch(
                    "CREATE TRIGGER fail_backup_rot_test BEFORE INSERT ON kv
                     WHEN NEW.key LIKE 'database/dbbackup-%'
                     BEGIN SELECT RAISE(ABORT, 'injected backup rot fail'); END;",
                )
                .unwrap();
            // Force backup interval to elapse so create_backup_and_rotate attempts a write.
            h.state.cache.lock().unwrap().last_backup_time = Some(0);
        }
        let mut updated_db = seed_db.clone();
        updated_db["apiType"] = json!("anthropic");
        let write_f10 = json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("x-if-match", &etag_before_f08)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&updated_db, false).unwrap()),
            200,
        )
        .await;
        assert_eq!(write_f10["success"], true);
        let etag_f10 = write_f10["etag"].as_str().unwrap().to_string();
        assert_ne!(etag_f10, etag_before_f08);
        {
            let db = h.state.db.lock().unwrap();
            db.conn().execute_batch("DROP TRIGGER fail_backup_rot_test;").unwrap();
        }
        let read_after_f10 = api.get("/api/read").header("file-path", &db_path).send().await.unwrap();
        assert_eq!(
            read_after_f10.headers().get("x-db-etag").unwrap().to_str().unwrap(),
            etag_f10
        );
        let doc_after_f10 = decode_risu_save(&read_after_f10.bytes().await.unwrap()).unwrap();
        assert_eq!(doc_after_f10["apiType"], "anthropic");

        // F-07: Corrupt config/unlisted-chat-posts must fail closed (HTTP 500)
        // on both /archive and /archive-batch.
        {
            let db = h.state.db.lock().unwrap();
            db.kv_set(UNLISTED_CHAT_POSTS_KEY, b"{corrupt-json").unwrap();
            let mut cache = h.state.cache.lock().unwrap();
            cache.unlisted_posts_state = pocketrisu_server::state::ObligationLoadState::Unloaded;
        }
        json_response(api.post("/api/characters/alice-1/archive").json(&json!({})), 500).await;
        json_response(
            api.post("/api/characters/archive-batch")
                .json(&json!({ "chaIds": ["alice-1"] })),
            500,
        )
        .await;
        {
            let db = h.state.db.lock().unwrap();
            db.kv_del(UNLISTED_CHAT_POSTS_KEY).unwrap();
            let mut cache = h.state.cache.lock().unwrap();
            cache.unlisted_posts_state = pocketrisu_server::state::ObligationLoadState::Unloaded;
        }

        // F-06: Corrupt DB blob on disk with cold db_cache must fail closed (HTTP 500)
        // on POST /api/write instead of bypassing x-if-match CAS.
        {
            let db = h.state.db.lock().unwrap();
            db.kv_set(DB_BLOB_KEY, b"not-valid-risusave-at-all").unwrap();
            let mut cache = h.state.cache.lock().unwrap();
            cache.db_cache.clear();
            cache.db_etag = None;
        }
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("x-if-match", "stale-etag")
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&seed_db, false).unwrap()),
            500,
        )
        .await;
        // Even without x-if-match, second load_db_cache_if_missing must fail closed 500.
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&seed_db, false).unwrap()),
            500,
        )
        .await;

        let _ = &mut h;
    });
}

#[test]
fn zero_clone_engine_cold_storage_and_2000_msg_delta_perf() {
    exercise(|h| async move {
        let api = h.api.clone();
        let db_path = hex::encode(DB_BLOB_KEY);

        // 1) Cold-storage sentinel non-caching test on GET delta + POST delta.
        let cold_uuid = "11111111-2222-3333-4444-555555555555";
        let cold_msgs = json!([
            { "role": "user", "data": "cold-msg-0", "chatId": "cm-0" },
            { "role": "char", "data": "cold-msg-1", "chatId": "cm-1" }
        ]);
        let cold_buf = encode_cold_storage_canonical_buffer(&json!({ "message": cold_msgs })).unwrap();
        {
            let db = h.state.db.lock().unwrap();
            db.kv_set(&format!("coldstorage/{cold_uuid}"), &cold_buf).unwrap();
        }
        let cold_db = json!({
            "characters": [{
                "chaId": "ColdOwner",
                "name": "Cold",
                "chats": [{
                    "id": "cold-c1",
                    "name": "Cold Chat",
                    "message": [{ "role": "char", "data": format!("{COLD_STORAGE_HEADER}{cold_uuid}") }]
                }]
            }]
        });
        json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&cold_db, false).unwrap()),
            200,
        )
        .await;

        let expected_cold_fps = message_fingerprints(cold_msgs.as_array().unwrap());
        let cold_fp1 = prefix_fingerprint(&expected_cold_fps, 1);
        let cold_fp2 = prefix_fingerprint(&expected_cold_fps, 2);

        // GET with delta base at 1 must restore cold storage and return only message[1].
        let cold_get = api
            .get("/api/chat-content/ColdOwner/0")
            .header("x-chat-id", "cold-c1")
            .header("x-chat-base-count", "1")
            .header("x-chat-base-fp", &cold_fp1)
            .send()
            .await
            .unwrap();
        assert_eq!(cold_get.status(), 200);
        assert_eq!(cold_get.headers()["x-chat-delta-base"], "1");
        assert_eq!(cold_get.headers()["x-chat-server-count"], "2");
        assert_eq!(cold_get.headers()["x-chat-server-fp"], cold_fp2.as_str());
        let cold_meta_fp = cold_get.headers()["x-chat-server-meta-fp"]
            .to_str()
            .unwrap()
            .to_string();
        let cold_delta_body = decode_risu_save(&cold_get.bytes().await.unwrap()).unwrap();
        assert_eq!(cold_delta_body["message"].as_array().unwrap().len(), 1);
        assert_eq!(cold_delta_body["message"][0]["data"], "cold-msg-1");

        // POST delta append onto the cold-storage chat must verify restored prefix and splice cleanly.
        json_response(
            api.post("/api/chat-content/ColdOwner/0")
                .header("x-chat-id", "cold-c1")
                .header("x-chat-base-count", "2")
                .header("x-chat-base-fp", &cold_fp2)
                .header("x-chat-base-total-count", "2")
                .header("x-chat-base-total-fp", &cold_fp2)
                .header("x-chat-base-meta-fp", &cold_meta_fp)
                .header("content-type", "application/octet-stream")
                .body(
                    encode_risu_save_legacy(
                        &json!({
                            "id": "cold-c1",
                            "name": "Cold Chat",
                            "message": [{ "role": "user", "data": "cold-msg-2", "chatId": "cm-2" }]
                        }),
                        false,
                    )
                    .unwrap(),
                ),
            200,
        )
        .await;
        let cold_after = api
            .get("/api/chat-content/ColdOwner/0")
            .header("x-chat-id", "cold-c1")
            .send()
            .await
            .unwrap();
        assert_eq!(cold_after.status(), 200);
        let cold_after_val = decode_risu_save(&cold_after.bytes().await.unwrap()).unwrap();
        assert_eq!(cold_after_val["message"].as_array().unwrap().len(), 3);
        assert_eq!(cold_after_val["message"][0]["data"], "cold-msg-0");
        assert_eq!(cold_after_val["message"][2]["data"], "cold-msg-2");

        // 2) 2,000-message chat /api/patch + delta POST/GET performance & correctness test.
        let msgs_2k: Vec<Value> = (0..2000)
            .map(|i| {
                json!({
                    "role": if i % 2 == 0 { "user" } else { "char" },
                    "data": format!("Long chat message payload number {i} with representative text content."),
                    "chatId": format!("m2k-{i}")
                })
            })
            .collect();
        let big_db = json!({
            "characters": [{
                "chaId": "PerfChar",
                "name": "Perf",
                "chats": [{
                    "id": "perf-chat-2k",
                    "name": "2K Chat",
                    "message": msgs_2k
                }]
            }],
            "apiType": "openai"
        });
        let write_big = json_response(
            api.post("/api/write")
                .header("file-path", &db_path)
                .header("content-type", "application/octet-stream")
                .body(encode_risu_save_legacy(&big_db, false).unwrap()),
            200,
        )
        .await;
        let expected_hash_big = write_big["serverHash"].as_str().unwrap().to_string();

        // Warm GET to initialize OnceLock fingerprints on StoredChat.
        let warm_get = api
            .get("/api/chat-content/PerfChar/0")
            .header("x-chat-id", "perf-chat-2k")
            .send()
            .await
            .unwrap();
        assert_eq!(warm_get.status(), 200);
        assert_eq!(warm_get.headers()["x-chat-server-count"], "2000");
        let fp_2000 = warm_get.headers()["x-chat-server-fp"]
            .to_str()
            .unwrap()
            .to_string();
        let meta_fp_2000 = warm_get.headers()["x-chat-server-meta-fp"]
            .to_str()
            .unwrap()
            .to_string();

        // Non-character /api/patch skips full_chat_store lock entirely (1B).
        let t_patch = std::time::Instant::now();
        json_response(
            api.post("/api/patch")
                .header("file-path", &db_path)
                .json(&json!({
                    "expectedHash": expected_hash_big,
                    "patch": [{ "op": "replace", "path": "/apiType", "value": "gemini" }]
                })),
            200,
        )
        .await;
        let patch_elapsed = t_patch.elapsed();
        assert!(
            patch_elapsed < Duration::from_secs(2),
            "non-character /api/patch took too long: {patch_elapsed:?}"
        );

        // 1-message delta append POST on warm 2,000-message chat (1A + 1C).
        let append_msg = json!({ "role": "user", "data": "msg-2000-appended", "chatId": "m2k-2000" });
        let append_body = encode_risu_save_legacy(
            &json!({
                "id": "perf-chat-2k",
                "name": "2K Chat",
                "message": [append_msg.clone()]
            }),
            false,
        )
        .unwrap();
        let t_delta = std::time::Instant::now();
        json_response(
            api.post("/api/chat-content/PerfChar/0")
                .header("x-chat-id", "perf-chat-2k")
                .header("x-chat-base-count", "2000")
                .header("x-chat-base-fp", &fp_2000)
                .header("x-chat-base-total-count", "2000")
                .header("x-chat-base-total-fp", &fp_2000)
                .header("x-chat-base-meta-fp", &meta_fp_2000)
                .header("content-type", "application/octet-stream")
                .body(append_body),
            200,
        )
        .await;
        let delta_elapsed = t_delta.elapsed();
        assert!(
            delta_elapsed < Duration::from_secs(2),
            "2,000-msg delta POST took too long: {delta_elapsed:?}"
        );

        // Delta GET from 2000 must return ONLY the 1 newly appended message and exact total fp.
        let delta_get = api
            .get("/api/chat-content/PerfChar/0")
            .header("x-chat-id", "perf-chat-2k")
            .header("x-chat-base-count", "2000")
            .header("x-chat-base-fp", &fp_2000)
            .send()
            .await
            .unwrap();
        assert_eq!(delta_get.status(), 200);
        assert_eq!(delta_get.headers()["x-chat-delta-base"], "2000");
        assert_eq!(delta_get.headers()["x-chat-server-count"], "2001");
        assert_eq!(delta_get.headers()["x-chat-server-meta-fp"], meta_fp_2000.as_str());
        let delta_decoded = decode_risu_save(&delta_get.bytes().await.unwrap()).unwrap();
        assert_eq!(delta_decoded["message"].as_array().unwrap().len(), 1);
        assert_eq!(delta_decoded["message"][0]["data"], "msg-2000-appended");
    });
}
