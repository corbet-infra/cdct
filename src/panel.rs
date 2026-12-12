//! `cdct panel`: the live GPU page of a cluster node.
//!
//! Three samplers fill one state: the card's memory from sysfs every two
//! seconds (30 minutes of history), the amdgpu records of the kernel log as
//! they arrive, and the GPU pods and node resources from the Kubernetes API
//! every five seconds. `GET /api/state` answers the state as JSON; `GET /`
//! answers the page, which draws it. The panel reads and never writes.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value};

/// The page; `{{name}}` is the panel's name.
pub const PAGE: &str = include_str!("panel.html");

const HISTORY: usize = 900;
const RECORDS: usize = 200;
const MESSAGE_CHARS: usize = 220;

/// Where the panel reads and what it serves on.
#[derive(Debug, Clone)]
pub struct PanelConfig {
    pub listen: String,
    /// The `class/drm` directory of sysfs.
    pub sys: PathBuf,
    pub kmsg: PathBuf,
    pub uptime: PathBuf,
    /// The Kubernetes API base address.
    pub kube: String,
    /// The service account directory: `token` and `ca.crt`.
    pub serviceaccount: PathBuf,
    /// The name the page shows.
    pub name: String,
    /// The label selector of the GPU tenants.
    pub managed_label: String,
    /// The namespaces whose pods the page lists, comma-separated.
    pub namespaces: String,
}

#[derive(Debug, Default, Serialize)]
struct Counters {
    page_fault: u64,
    ring_timeout: u64,
    gpu_reset: u64,
}

#[derive(Debug, Serialize)]
struct Record {
    t: i64,
    pri: i64,
    msg: String,
}

#[derive(Debug, Serialize)]
struct State {
    card: Option<String>,
    vram_total: i64,
    vram_used: i64,
    gtt_total: i64,
    gtt_used: i64,
    history: Vec<(i64, i64, i64)>,
    kmsg: Vec<Record>,
    counters: Counters,
    tenants: Vec<Value>,
    pods: Vec<Value>,
    allocatable: Map<String, Value>,
    started: f64,
    kube_ok: bool,
    kmsg_ok: bool,
}

type Shared = Arc<Mutex<State>>;

fn lock(state: &Shared) -> MutexGuard<'_, State> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Serve the panel until the process ends.
pub fn run(config: PanelConfig) -> io::Result<()> {
    let listener = TcpListener::bind(&config.listen)?;
    let state: Shared = Arc::new(Mutex::new(State {
        card: None,
        vram_total: 0,
        vram_used: 0,
        gtt_total: 0,
        gtt_used: 0,
        history: Vec::new(),
        kmsg: Vec::new(),
        counters: Counters::default(),
        tenants: Vec::new(),
        pods: Vec::new(),
        allocatable: Map::new(),
        started: now(),
        kube_ok: false,
        kmsg_ok: false,
    }));
    let config = Arc::new(config);
    for sampler in [sysfs_loop, kmsg_loop, kube_loop] {
        let (state, config) = (state.clone(), config.clone());
        thread::spawn(move || sampler(&state, &config));
    }
    let page = Arc::new(PAGE.replace("{{name}}", &config.name));
    for stream in listener.incoming().flatten() {
        let (state, page) = (state.clone(), page.clone());
        thread::spawn(move || {
            let _ = answer(stream, &state, &page);
        });
    }
    Ok(())
}

fn answer(stream: TcpStream, state: &Shared, page: &str) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 || header.trim().is_empty() {
            break;
        }
    }
    let mut words = line.split_whitespace();
    let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let (code, ctype, body): (u16, &str, Vec<u8>) = if path.is_empty() {
        (400, "text/plain", b"bad request".to_vec())
    } else if method != "GET" {
        (501, "text/plain", b"unsupported method".to_vec())
    } else if path.starts_with("/api/state") {
        let body = serde_json::to_vec(&*lock(state)).map_err(io::Error::other)?;
        (200, "application/json", body)
    } else if path == "/" || path.starts_with("/index") {
        (200, "text/html; charset=utf-8", page.as_bytes().to_vec())
    } else {
        (404, "text/plain", b"gpu-panel: not found".to_vec())
    };
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Not Implemented",
    };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.0 {code} {reason}\r\nContent-Type: {ctype}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()
}

fn read_number(path: &Path) -> i64 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// The card with the most VRAM: its `device` directory.
fn find_card(sys: &Path) -> Option<PathBuf> {
    let mut best: Option<(PathBuf, i64)> = None;
    for entry in std::fs::read_dir(sys).ok()?.flatten() {
        let device = entry.path().join("device");
        let total = device.join("mem_info_vram_total");
        if !total.is_file() {
            continue;
        }
        let Some(size) = std::fs::read_to_string(&total)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok())
        else {
            continue;
        };
        if size > best.as_ref().map_or(0, |(_, s)| *s) {
            best = Some((device, size));
        }
    }
    best.map(|(device, _)| device)
}

fn sysfs_loop(state: &Shared, config: &PanelConfig) {
    let card = find_card(&config.sys);
    lock(state).card = card.as_ref().map(|c| c.to_string_lossy().into_owned());
    loop {
        if let Some(card) = &card {
            let vram_used = read_number(&card.join("mem_info_vram_used"));
            let vram_total = read_number(&card.join("mem_info_vram_total"));
            let gtt_used = read_number(&card.join("mem_info_gtt_used"));
            let gtt_total = read_number(&card.join("mem_info_gtt_total"));
            let mut s = lock(state);
            s.vram_used = vram_used;
            s.vram_total = vram_total;
            s.gtt_used = gtt_used;
            s.gtt_total = gtt_total;
            s.history.push((now().round() as i64, vram_used, gtt_used));
            let excess = s.history.len().saturating_sub(HISTORY);
            s.history.drain(..excess);
        }
        thread::sleep(Duration::from_secs(2));
    }
}

fn classify(message: &str) -> Option<fn(&mut Counters)> {
    let lower = message.to_lowercase();
    if lower.contains("page fault") {
        Some(|c| c.page_fault += 1)
    } else if lower.contains("timeout") {
        Some(|c| c.ring_timeout += 1)
    } else if lower.contains("reset") {
        Some(|c| c.gpu_reset += 1)
    } else {
        None
    }
}

/// One kernel log record `pri,seq,usec[,flags];message`, if it is an amdgpu line.
fn parse_record(raw: &str, boot: f64) -> Option<Record> {
    let (meta, message) = raw.split_once(';')?;
    let mut fields = meta.split(',');
    let (pri, _seq, usec) = (fields.next()?, fields.next()?, fields.next()?);
    let usec: i64 = usec.trim().parse().ok()?;
    let pri: i64 = pri.trim().parse().ok()?;
    if !message.to_lowercase().contains("amdgpu") {
        return None;
    }
    Some(Record {
        t: (boot + usec as f64 / 1e6).round() as i64,
        pri: pri & 7,
        msg: message.trim().chars().take(MESSAGE_CHARS).collect(),
    })
}

fn kmsg_loop(state: &Shared, config: &PanelConfig) {
    loop {
        if let Err(error) = follow_kmsg(state, config) {
            println!("kmsg: {error}");
            lock(state).kmsg_ok = false;
        }
        thread::sleep(Duration::from_secs(3));
    }
}

/// Follow the kernel log from its end: every read of `/dev/kmsg` is one record.
/// Returns Ok when records were overrun, so the caller reopens.
fn follow_kmsg(state: &Shared, config: &PanelConfig) -> io::Result<()> {
    let mut kmsg = File::open(&config.kmsg)?;
    // Only new records: the history would seed the counters unfairly.
    kmsg.seek(SeekFrom::End(0))?;
    lock(state).kmsg_ok = true;
    let uptime = std::fs::read_to_string(&config.uptime)?;
    let uptime: f64 = uptime
        .split_whitespace()
        .next()
        .and_then(|first| first.parse().ok())
        .ok_or_else(|| io::Error::other("unreadable uptime"))?;
    let boot = now() - uptime;
    let mut buffer = vec![0_u8; 8192];
    loop {
        let read = match kmsg.read(&mut buffer) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if read == 0 {
            // A regular file at its end; the device blocks instead.
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        let raw = String::from_utf8_lossy(&buffer[..read]);
        let Some(record) = parse_record(&raw, boot) else {
            continue;
        };
        let count = classify(&record.msg);
        let mut s = lock(state);
        if let Some(count) = count {
            count(&mut s.counters);
        }
        s.kmsg.push(record);
        let excess = s.kmsg.len().saturating_sub(RECORDS);
        s.kmsg.drain(..excess);
    }
}

/// Percent-encode a query value as the panel always did: everything but
/// letters, digits, `_.-~` and `/`.
fn quote(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"_.-~/".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// `value` unless it is missing, null, false or empty.
fn or_empty(value: Option<&Value>) -> Value {
    if truthy(value) {
        value.cloned().unwrap_or(Value::Null)
    } else {
        Value::Object(Map::new())
    }
}

fn pod_row(item: &Value) -> Result<Value, String> {
    let metadata = item.get("metadata").ok_or("a pod without metadata")?;
    let ns = metadata
        .get("namespace")
        .ok_or("a pod without a namespace")?;
    let name = metadata.get("name").ok_or("a pod without a name")?;
    let status = or_empty(item.get("status"));
    let first = status
        .get("containerStatuses")
        .filter(|list| truthy(Some(list)))
        .and_then(|list| list.get(0))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let spec = or_empty(item.get("spec"));
    let labels = or_empty(metadata.get("labels"));
    let or = |value: Option<&Value>, default: Value| value.cloned().unwrap_or(default);
    let mut row = Map::new();
    row.insert("ns".into(), ns.clone());
    row.insert("name".into(), name.clone());
    row.insert("priority".into(), or(spec.get("priority"), 0.into()));
    row.insert("ready".into(), truthy(first.get("ready")).into());
    row.insert("restarts".into(), or(first.get("restartCount"), 0.into()));
    row.insert("phase".into(), or(status.get("phase"), "?".into()));
    row.insert(
        "engine".into(),
        or(labels.get("nixgpu.corbet.ch/engine"), "".into()),
    );
    row.insert("started".into(), or(status.get("startTime"), "".into()));
    Ok(Value::Object(row))
}

// ring keeps the static build free of a C toolchain beyond `cc`; its provider is marked deprecated
// only for lacking post-quantum key exchange, which the in-cluster API link does not need.
#[allow(deprecated)]
fn kube_agent(config: &PanelConfig) -> Result<ureq::Agent, String> {
    use ureq::tls::{PemItem, RootCerts, TlsConfig, parse_pem};
    let pem = std::fs::read(config.serviceaccount.join("ca.crt")).map_err(|e| e.to_string())?;
    let certs: Vec<_> = parse_pem(&pem)
        .filter_map(|item| match item {
            Ok(PemItem::Certificate(cert)) => Some(cert.to_owned()),
            _ => None,
        })
        .collect();
    if certs.is_empty() {
        return Err("no certificate in ca.crt".into());
    }
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::Specific(Arc::new(certs)))
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    Ok(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(8)))
        .build()
        .into())
}

fn kube_get(agent: &ureq::Agent, config: &PanelConfig, path: &str) -> Result<Value, String> {
    let token =
        std::fs::read_to_string(config.serviceaccount.join("token")).map_err(|e| e.to_string())?;
    let body = agent
        .get(format!("{}{path}", config.kube))
        .header("Authorization", format!("Bearer {token}"))
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(256 * 1024 * 1024)
        .read_to_vec()
        .map_err(|e| e.to_string())?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

fn items(list: &Value) -> Result<&Vec<Value>, String> {
    list.get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "a list without items".to_owned())
}

/// One answer of the API: the tenants, the listed pods, the GPU resources.
type Cluster = (Vec<Value>, Vec<Value>, Map<String, Value>);

fn kube_once(config: &PanelConfig) -> Result<Cluster, String> {
    let agent = kube_agent(config)?;
    let selector = format!(
        "/api/v1/pods?labelSelector={}",
        quote(&config.managed_label)
    );
    let tenants = items(&kube_get(&agent, config, &selector)?)?
        .iter()
        .map(pod_row)
        .collect::<Result<_, _>>()?;
    let mut pods = Vec::new();
    for ns in config.namespaces.split(',') {
        let list = kube_get(&agent, config, &format!("/api/v1/namespaces/{ns}/pods"))?;
        for item in items(&list)? {
            pods.push(pod_row(item)?);
        }
    }
    let mut allocatable = Map::new();
    for node in items(&kube_get(&agent, config, "/api/v1/nodes")?)? {
        let resources = node
            .get("status")
            .map(|status| or_empty(status.get("allocatable")));
        if let Some(Value::Object(resources)) = resources {
            for (key, value) in resources {
                if key.starts_with("devic.es/") || key == "amd.com/gpu" {
                    allocatable.insert(key, value);
                }
            }
        }
    }
    Ok((tenants, pods, allocatable))
}

fn kube_loop(state: &Shared, config: &PanelConfig) {
    loop {
        match kube_once(config) {
            Ok((tenants, pods, allocatable)) => {
                let mut s = lock(state);
                s.tenants = tenants;
                s.pods = pods;
                s.allocatable = allocatable;
                s.kube_ok = true;
            }
            Err(error) => {
                println!("kube: {error}");
                lock(state).kube_ok = false;
            }
        }
        thread::sleep(Duration::from_secs(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_keeps_the_slash_and_encodes_the_equals_sign() {
        assert_eq!(
            quote("nixgpu.corbet.ch/managed=true"),
            "nixgpu.corbet.ch/managed%3Dtrue"
        );
    }

    #[test]
    fn a_record_without_amdgpu_is_skipped() {
        assert!(parse_record("6,1,100,-;usb 1-1: new device\n", 0.0).is_none());
        assert!(parse_record("6,1;amdgpu: too few fields\n", 0.0).is_none());
    }
}
