//! The GPU panel's contract, pinned from the panel it replaces.
//!
//! Each scenario starts the panel under test as a child process on recorded
//! inputs: a sysfs tree, a kernel log file, an uptime file and a service
//! account directory in a temporary directory, and a fake Kubernetes API on a
//! loopback port. The panel under test is `cdct panel`; set
//! `CDCT_PANEL_UNDER_TEST` to a command (split on spaces) to hold another
//! implementation to the same contract with the same arguments.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const TOKEN: &str = "fixture-token";
const NAME: &str = "gpu.example.test";
const PAGE: &str = include_str!("../../src/panel.html");
const GIB: u64 = 1024 * 1024 * 1024;
const DEFAULT_NAMESPACES: [&str; 5] = ["comfy", "llm", "tts", "gpu-platform", "autoscale"];
const LABEL_QUERY: &str = "/api/v1/pods?labelSelector=nixgpu.corbet.ch/managed%3Dtrue";

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cdct-panel-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The recorded Kubernetes API: one answer per path, every path it was asked.
struct FakeKube {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
    down: Arc<AtomicBool>,
}

fn fake_kube(answers: Vec<(String, Value)>) -> FakeKube {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let down = Arc::new(AtomicBool::new(false));
    let (seen2, down2) = (seen.clone(), down.clone());
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let path = line.split(' ').nth(1).unwrap_or("").to_owned();
            let mut auth = String::new();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap_or(0) == 0 || header == "\r\n" {
                    break;
                }
                if let Some((key, value)) = header.split_once(':')
                    && key.eq_ignore_ascii_case("authorization")
                {
                    auth = value.trim().to_owned();
                }
            }
            seen2.lock().unwrap().push(path.clone());
            let known = answers
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, v)| v.clone());
            let (status, body) = if down2.load(Ordering::SeqCst) {
                ("500 Internal Server Error", "{}".to_owned())
            } else if auth != format!("Bearer {TOKEN}") {
                ("401 Unauthorized", "{}".to_owned())
            } else if let Some(value) = known {
                ("200 OK", value.to_string())
            } else if path.starts_with("/api/v1/namespaces/") {
                ("200 OK", json!({"items": []}).to_string())
            } else {
                ("404 Not Found", "{}".to_owned())
            };
            let mut stream = reader.into_inner();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    FakeKube { url, seen, down }
}

/// The recorded host: a sysfs `class/drm` tree, the kernel log and the uptime.
struct Host {
    dir: PathBuf,
    sys: PathBuf,
    kmsg: PathBuf,
}

fn host(label: &str, cards: &[(&str, Option<[u64; 4]>)]) -> Host {
    let dir = scratch(label);
    let sys = dir.join("drm");
    for (card, memory) in cards {
        let device = sys.join(card).join("device");
        std::fs::create_dir_all(&device).unwrap();
        if let Some([vram_total, vram_used, gtt_total, gtt_used]) = memory {
            for (file, value) in [
                ("mem_info_vram_total", vram_total),
                ("mem_info_vram_used", vram_used),
                ("mem_info_gtt_total", gtt_total),
                ("mem_info_gtt_used", gtt_used),
            ] {
                std::fs::write(device.join(file), format!("{value}\n")).unwrap();
            }
        }
    }
    std::fs::create_dir_all(&sys).unwrap();
    let kmsg = dir.join("kmsg");
    // A record from before the panel started: it must never be counted.
    std::fs::write(&kmsg, "4,90,900000000,-;amdgpu: GPU reset begin!\n").unwrap();
    std::fs::write(dir.join("uptime"), "1000.00 4000.00\n").unwrap();
    let sa = dir.join("sa");
    std::fs::create_dir_all(&sa).unwrap();
    std::fs::write(sa.join("token"), TOKEN).unwrap();
    std::fs::write(sa.join("ca.crt"), include_str!("panelca.pem")).unwrap();
    Host { dir, sys, kmsg }
}

struct Panel {
    child: Child,
    addr: String,
}

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(host: &Host, kube: &FakeKube, namespaces: Option<&str>) -> Panel {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let mut command = match std::env::var("CDCT_PANEL_UNDER_TEST") {
        Ok(under_test) if !under_test.trim().is_empty() => {
            let mut words = under_test.split_whitespace();
            let mut command = Command::new(words.next().unwrap());
            command.args(words);
            command
        }
        _ => Command::new(env!("CARGO_BIN_EXE_cdct")),
    };
    command
        .arg("panel")
        .args(["--listen", &addr, "--kube", &kube.url, "--name", NAME])
        .arg("--sys")
        .arg(&host.sys)
        .arg("--kmsg")
        .arg(&host.kmsg)
        .arg("--uptime")
        .arg(host.dir.join("uptime"))
        .arg("--serviceaccount")
        .arg(host.dir.join("sa"))
        .env_remove("MANAGED_LABEL")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    match namespaces {
        Some(list) => command.env("PANEL_NS", list),
        None => command.env_remove("PANEL_NS"),
    };
    let panel = Panel {
        child: command.spawn().expect("start the panel under test"),
        addr,
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(&panel.addr).is_err() {
        assert!(
            Instant::now() < deadline,
            "the panel never listened on {}",
            panel.addr
        );
        thread::sleep(Duration::from_millis(50));
    }
    panel
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn request(panel: &Panel, method: &str, path: &str) -> Reply {
    let mut stream = TcpStream::connect(&panel.addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(stream, "{method} {path} HTTP/1.0\r\nHost: panel\r\n\r\n").unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a header block");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Reply {
        status,
        headers,
        body: raw[split + 4..].to_vec(),
    }
}

fn state(panel: &Panel) -> Value {
    let reply = request(panel, "GET", "/api/state");
    assert_eq!(reply.status, 200);
    serde_json::from_slice(&reply.body).expect("the state is JSON")
}

/// Ask until `ready` holds; the samplers run every few seconds.
fn state_when(panel: &Panel, what: &str, ready: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = state(panel);
        if ready(&state) {
            return state;
        }
        assert!(Instant::now() < deadline, "never {what}: {state}");
        thread::sleep(Duration::from_millis(200));
    }
}

fn pod(ns: &str, name: &str) -> Value {
    json!({
        "metadata": {"namespace": ns, "name": name, "labels": {"nixgpu.corbet.ch/engine": "vulkan"}},
        "spec": {"priority": 1000},
        "status": {
            "phase": "Running", "startTime": "2026-01-01T00:00:00Z",
            "containerStatuses": [{"ready": true, "restartCount": 3}, {"ready": false}],
        },
    })
}

fn bare_pod(ns: &str, name: &str) -> Value {
    json!({"metadata": {"namespace": ns, "name": name}})
}

fn row(ns: &str, name: &str) -> Value {
    json!({"ns": ns, "name": name, "priority": 1000, "ready": true, "restarts": 3,
           "phase": "Running", "engine": "vulkan", "started": "2026-01-01T00:00:00Z"})
}

fn bare_row(ns: &str, name: &str) -> Value {
    json!({"ns": ns, "name": name, "priority": 0, "ready": false, "restarts": 0,
           "phase": "?", "engine": "", "started": ""})
}

fn cluster() -> Vec<(String, Value)> {
    vec![
        (
            LABEL_QUERY.to_owned(),
            json!({"items": [pod("llm", "broker")]}),
        ),
        (
            "/api/v1/namespaces/comfy/pods".to_owned(),
            json!({"items": [pod("comfy", "ui"), bare_pod("comfy", "job")]}),
        ),
        (
            "/api/v1/namespaces/llm/pods".to_owned(),
            json!({"items": [pod("llm", "broker")]}),
        ),
        (
            "/api/v1/nodes".to_owned(),
            json!({"items": [
                {"status": {"allocatable": {"cpu": "32", "devic.es/gpu": "1", "amd.com/gpu": "1", "memory": "64Gi"}}},
                {"status": {}},
                {"status": {"allocatable": {"devic.es/vram": "16"}}},
            ]}),
        ),
    ]
}

const KEYS: [&str; 14] = [
    "allocatable",
    "card",
    "counters",
    "gtt_total",
    "gtt_used",
    "history",
    "kmsg",
    "kmsg_ok",
    "kube_ok",
    "pods",
    "started",
    "tenants",
    "vram_total",
    "vram_used",
];

fn assert_shape(state: &Value) {
    let mut keys: Vec<&str> = state
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, KEYS, "the state has exactly these keys");
    let started = state["started"].as_f64().expect("started is a number");
    assert!(
        (now() - started).abs() < 60.0,
        "started is the start time: {started}"
    );
    assert_eq!(
        state["allocatable"],
        json!({"devic.es/gpu": "1", "amd.com/gpu": "1", "devic.es/vram": "16"}),
        "only the GPU resources of every node"
    );
}

#[test]
fn panel_without_a_card_serves_the_page_and_an_empty_card() {
    let kube = fake_kube(cluster());
    let host = host("nocard", &[("card0", None), ("renderD128", None)]);
    let panel = start(&host, &kube, None);
    let state = state_when(&panel, "kube_ok and kmsg_ok", |s| {
        s["kube_ok"] == true && s["kmsg_ok"] == true
    });
    assert_shape(&state);
    assert_eq!(state["card"], Value::Null);
    for key in ["vram_total", "vram_used", "gtt_total", "gtt_used"] {
        assert_eq!(state[key], 0, "{key}");
    }
    assert_eq!(state["history"], json!([]), "no card, no samples");
    assert_eq!(
        state["kmsg"],
        json!([]),
        "records from before the start are skipped"
    );
    assert_eq!(
        state["counters"],
        json!({"page_fault": 0, "ring_timeout": 0, "gpu_reset": 0})
    );
    assert_eq!(state["tenants"], json!([row("llm", "broker")]));
    assert_eq!(
        state["pods"],
        json!([
            row("comfy", "ui"),
            bare_row("comfy", "job"),
            row("llm", "broker")
        ]),
        "the default namespaces, in order"
    );
    let seen = kube.seen.lock().unwrap().clone();
    assert!(
        seen.iter().any(|p| p == LABEL_QUERY),
        "the label selector is quoted: {seen:?}"
    );
    for ns in DEFAULT_NAMESPACES {
        assert!(
            seen.contains(&format!("/api/v1/namespaces/{ns}/pods")),
            "{ns}: {seen:?}"
        );
    }

    let page = PAGE.replace("{{name}}", NAME);
    for path in ["/", "/index.html", "/index"] {
        let reply = request(&panel, "GET", path);
        assert_eq!(reply.status, 200, "{path}");
        assert_eq!(
            reply.header("content-type"),
            Some("text/html; charset=utf-8"),
            "{path}"
        );
        assert_eq!(reply.header("cache-control"), Some("no-store"), "{path}");
        assert_eq!(String::from_utf8(reply.body).unwrap(), page, "{path}");
    }
    let reply = request(&panel, "GET", "/api/state?now=1");
    assert_eq!(reply.status, 200);
    assert_eq!(reply.header("content-type"), Some("application/json"));
    assert_eq!(reply.header("cache-control"), Some("no-store"));
    for path in ["/favicon.ico", "/api", "/app.py"] {
        let reply = request(&panel, "GET", path);
        assert_eq!(reply.status, 404, "{path}");
        assert_eq!(reply.header("content-type"), Some("text/plain"), "{path}");
        assert_eq!(reply.body, b"gpu-panel: not found", "{path}");
    }
    assert_eq!(
        request(&panel, "POST", "/api/state").status,
        501,
        "only GET is served"
    );
}

#[test]
fn panel_with_an_idle_card_samples_the_largest_card() {
    let kube = fake_kube(cluster());
    let host = host(
        "idle",
        &[
            ("card0", Some([GIB, 1, 2 * GIB, 2])),
            ("card1", Some([16 * GIB, 3 * GIB, 32 * GIB, GIB])),
            ("card2", None),
        ],
    );
    let panel = start(&host, &kube, Some("comfy"));
    let state = state_when(&panel, "two samples", |s| {
        s["kube_ok"] == true && s["history"].as_array().is_some_and(|h| h.len() >= 2)
    });
    assert_shape(&state);
    let card = host.sys.join("card1").join("device");
    assert_eq!(
        state["card"],
        json!(card.to_str().unwrap()),
        "the card with the most VRAM"
    );
    assert_eq!(state["vram_total"], json!(16 * GIB));
    assert_eq!(state["vram_used"], json!(3 * GIB));
    assert_eq!(state["gtt_total"], json!(32 * GIB));
    assert_eq!(state["gtt_used"], json!(GIB));
    for sample in state["history"].as_array().unwrap() {
        let sample = sample
            .as_array()
            .expect("a sample is [time, vram_used, gtt_used]");
        assert_eq!(sample.len(), 3);
        assert!(
            (sample[0].as_f64().unwrap() - now()).abs() < 30.0,
            "whole seconds: {sample:?}"
        );
        assert!(
            sample[0].is_i64() || sample[0].is_u64(),
            "time is an integer"
        );
        assert_eq!(
            (sample[1].clone(), sample[2].clone()),
            (json!(3 * GIB), json!(GIB))
        );
    }
    assert_eq!(
        state["pods"],
        json!([row("comfy", "ui"), bare_row("comfy", "job")]),
        "PANEL_NS"
    );
    assert_eq!(state["kmsg"], json!([]));
    assert!(
        !kube
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("/namespaces/llm/"))
    );
}

fn append(kmsg: &Path, record: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(kmsg).unwrap();
    file.write_all(record.as_bytes()).unwrap();
    drop(file);
    // One record per read, as /dev/kmsg hands them out.
    thread::sleep(Duration::from_millis(700));
}

#[test]
fn panel_with_a_faulting_card_counts_kernel_records_and_marks_a_lost_api() {
    let kube = fake_kube(cluster());
    let host = host(
        "faulting",
        &[("card1", Some([16 * GIB, 15 * GIB, 32 * GIB, 8 * GIB]))],
    );
    let panel = start(&host, &kube, Some("comfy"));
    state_when(&panel, "ready", |s| {
        s["kube_ok"] == true && s["kmsg_ok"] == true
    });
    let long = "x".repeat(300);
    for record in [
        "3,100,990000000,-;amdgpu 0000:03:00.0: [gfxhub] page fault (src_id:0)\n".to_owned(),
        "6,101,990500000,-;usb 1-1: new high-speed USB device\n".to_owned(),
        "a record without a separator\n".to_owned(),
        "6,102,notanumber,-;amdgpu: GPU reset begin!\n".to_owned(),
        "11,103,991000000,-;AMDGPU ring gfx_0.0.0 timeout, signaled seq=1\n".to_owned(),
        "4,104,992000000,-;amdgpu: GPU reset begin!\n".to_owned(),
        format!("6,105,993000000,-;  amdgpu: {long}\n"),
    ] {
        append(&host.kmsg, &record);
    }
    let state = state_when(&panel, "four kernel records", |s| {
        s["kmsg"].as_array().is_some_and(|k| k.len() >= 4)
    });
    assert_shape(&state);
    assert_eq!(
        state["counters"],
        json!({"page_fault": 1, "ring_timeout": 1, "gpu_reset": 1})
    );
    let records = state["kmsg"].as_array().unwrap();
    let base = now() - 1000.0;
    let expect = [
        (
            990.0,
            3,
            "amdgpu 0000:03:00.0: [gfxhub] page fault (src_id:0)".to_owned(),
        ),
        (
            991.0,
            3,
            "AMDGPU ring gfx_0.0.0 timeout, signaled seq=1".to_owned(),
        ),
        (992.0, 4, "amdgpu: GPU reset begin!".to_owned()),
        (
            993.0,
            6,
            format!("amdgpu: {long}").chars().take(220).collect(),
        ),
    ];
    assert_eq!(records.len(), expect.len(), "{records:?}");
    for (record, (offset, pri, msg)) in records.iter().zip(expect) {
        let keys: Vec<&str> = record
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys.len(), 3, "a record is {{t, pri, msg}}: {record}");
        assert!(
            (record["t"].as_f64().unwrap() - (base + offset)).abs() < 30.0,
            "{record}"
        );
        assert!(
            record["t"].is_i64() || record["t"].is_u64(),
            "t is whole seconds"
        );
        assert_eq!(record["pri"], pri);
        assert_eq!(record["msg"], json!(msg));
    }
    assert_eq!(state["vram_used"], json!(15 * GIB));

    kube.down.store(true, Ordering::SeqCst);
    let state = state_when(&panel, "kube_ok false", |s| s["kube_ok"] == false);
    assert_eq!(
        state["pods"],
        json!([row("comfy", "ui"), bare_row("comfy", "job")]),
        "the last answer stays"
    );
    assert_eq!(state["tenants"], json!([row("llm", "broker")]));
}
