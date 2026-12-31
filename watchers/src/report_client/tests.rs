use super::*;
use serde_json::json;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
struct Received {
    path: String,
    event: Value,
    accepted: bool,
}

struct Server {
    addr: SocketAddr,
    healthy: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    heartbeats: Arc<Mutex<Vec<Received>>>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let healthy = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let heartbeats = Arc::new(Mutex::new(Vec::new()));
        let server_healthy = Arc::clone(&healthy);
        let server_stopped = Arc::clone(&stopped);
        let server_requests = Arc::clone(&requests);
        let server_heartbeats = Arc::clone(&heartbeats);
        let worker = thread::spawn(move || {
            while !server_stopped.load(Ordering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let Some((path, body)) = read_request(&mut stream) else {
                    continue;
                };
                server_requests.fetch_add(1, Ordering::SeqCst);
                let is_heartbeat = path.contains("/heartbeat?");
                let accepted = !is_heartbeat || server_healthy.load(Ordering::SeqCst);
                if is_heartbeat {
                    server_heartbeats.lock().unwrap().push(Received {
                        path,
                        event: serde_json::from_slice(&body).unwrap(),
                        accepted,
                    });
                }
                let status = if accepted {
                    "200 OK"
                } else {
                    "500 Server Error"
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        Self {
            addr,
            healthy,
            stopped,
            requests,
            heartbeats,
            worker: Some(worker),
        }
    }

    fn wait_for(&self, predicate: impl Fn(&[Received]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let records = self.heartbeats.lock().unwrap().clone();
            if predicate(&records) {
                return;
            }
            assert!(Instant::now() < deadline, "HTTP records: {records:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn assert_delivered(&self, queued: &[Value]) {
        self.wait_for(|records| {
            queued.iter().all(|request| {
                records.iter().any(|record| {
                    record.accepted
                        && record.path.contains(&format!(
                            "/buckets/{}/heartbeat?",
                            request["bucket_id"].as_str().unwrap()
                        ))
                        && record.event == request["event"]
                })
            })
        });
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            worker.join().unwrap();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .ok()?;
    let mut bytes = Vec::new();
    let header_end = loop {
        if let Some(position) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break position + 4;
        }
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 || bytes.len() > 64 * 1024 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
    };
    let header = std::str::from_utf8(&bytes[..header_end]).ok()?;
    let path = header.split_whitespace().nth(1)?.to_string();
    let length: usize = header
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(Some(0), |(_, value)| value.trim().parse().ok())?;
    while bytes.len() < header_end + length {
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer).ok()?;
        if read == 0 {
            return None;
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
    Some((path, bytes[header_end..header_end + length].to_vec()))
}

fn config(port: u16) -> Config {
    Config {
        host: "127.0.0.1".to_string(),
        port,
        api_key: None,
        idle_timeout: TimeDelta::seconds(30),
        poll_time_idle: TimeDelta::seconds(1),
        poll_time_window: TimeDelta::seconds(1),
        no_server: false,
        filters: Vec::new(),
    }
}

fn client(server: &Server, path: &Path) -> ReportClient {
    let config = config(server.addr.port());
    let client = AwClient::new(&config.host, config.port, "awatcher-test").unwrap();
    let queue = client.request_queue_at(path.to_path_buf()).unwrap();
    let idle_bucket_name = "aw-watcher-afk_test".to_string();
    let active_window_bucket_name = "aw-watcher-window_test".to_string();
    queue.register_bucket(&idle_bucket_name, "afkstatus");
    queue.register_bucket(&active_window_bucket_name, "currentwindow");
    ReportClient {
        client,
        config,
        queue: Some(queue),
        idle_bucket_name,
        active_window_bucket_name,
    }
}

async fn record_samples(client: &ReportClient, path: &Path) -> Vec<Value> {
    let timestamp = "2026-12-31T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
    client
        .ping(true, timestamp, TimeDelta::seconds(9))
        .await
        .unwrap();
    client
        .send_active_window("test-app", "before rejection")
        .await
        .unwrap();
    client.flush().unwrap();
    let queued: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(queued.len(), 2);
    let idle = queued
        .iter()
        .find(|entry| entry["bucket_id"] == "aw-watcher-afk_test")
        .unwrap();
    assert_eq!(idle["event"]["timestamp"], json!(timestamp));
    assert_eq!(idle["event"]["duration"].as_f64(), Some(9.0));
    assert_eq!(idle["event"]["data"], json!({"status": "afk"}));
    let window = queued
        .iter()
        .find(|entry| entry["bucket_id"] == "aw-watcher-window_test")
        .unwrap();
    assert_eq!(
        window["event"]["data"],
        json!({"app": "test-app", "title": "before rejection"})
    );
    queued
}

#[tokio::test]
async fn server_500_recovery_delivers_original_window_and_afk_samples() {
    let server = Server::new();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("heartbeats.jsonl");
    let client = client(&server, &path);
    let queued = record_samples(&client, &path).await;
    server.wait_for(|records| records.iter().any(|record| !record.accepted));
    assert!(!client.queue.as_ref().unwrap().is_empty());
    server.healthy.store(true, Ordering::SeqCst);
    server.assert_delivered(&queued);
}

#[tokio::test]
async fn rejected_samples_survive_flush_drop_and_reopen_for_both_buckets() {
    let server = Server::new();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("heartbeats.jsonl");
    let first = client(&server, &path);
    let queued = record_samples(&first, &path).await;
    server.wait_for(|records| records.iter().any(|record| !record.accepted));
    drop(first);
    assert!(server
        .heartbeats
        .lock()
        .unwrap()
        .iter()
        .all(|record| !record.accepted));
    server.healthy.store(true, Ordering::SeqCst);
    let _reopened = client(&server, &path);
    server.assert_delivered(&queued);
}

#[tokio::test]
async fn no_server_neither_opens_a_queue_nor_sends_requests() {
    let server = Server::new();
    let mut config = config(server.addr.port());
    config.no_server = true;
    let client = ReportClient::new(config).await.unwrap();
    assert!(client.queue.is_none());
    client
        .ping(false, Utc::now(), TimeDelta::zero())
        .await
        .unwrap();
    client.send_active_window("app", "title").await.unwrap();
    client.flush().unwrap();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(server.requests.load(Ordering::SeqCst), 0);
}

#[test]
fn queues_are_scoped_to_the_server_host_and_port() {
    let path = queue_path("127.0.0.1", 5600).unwrap();
    assert_eq!(path, queue_path("127.0.0.1", 5600).unwrap());
    assert_ne!(path, queue_path("127.0.0.1", 5666).unwrap());
    assert_ne!(path, queue_path("other-server.example", 5600).unwrap());
}
