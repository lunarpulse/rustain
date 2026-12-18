//! Story 24.4 black-box witnesses: signed work receipts (ADR-24-4-01).
//!
//! The real `rustain` binary writes a task record on `ask` (a loopback provider stands in for
//! the model), `session work-record export` signs it with the node key and publishes a new
//! private file, and `session work-record verify` checks that file offline. The independent
//! oracle here rebuilds the signed transcript from the ADR with `serde_json` + `ed25519-dalek`
//! and never calls the product's receipt code. Every data root is a private temp tree.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use ed25519_dalek::pkcs8::DecodePrivateKey;
use ed25519_dalek::{Signer, SigningKey, Verifier, VerifyingKey};
use rustain::adapters::rap::IdentityKeyStore;
use rustain::domain::models::work_record as wr;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const MODEL: &str = "work-receipt-fixture-model";
const SENTINEL: &str = "PROMPT-SENTINEL-24-4-9c1e-never-recorded";
const DOMAIN: &[u8] = b"rustain.workrecord.";
/// The wrong domain the control signatures use (otherwise the identical transcript).
const WRONG_DOMAIN: &[u8] = b"rustain.workrecord.receipt-alt\0";

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn reply(text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "model": MODEL, "done": true, "done_reason": "stop",
            "message": {"role": "assistant", "content": text},
            "prompt_eval_count": 3, "eval_count": 2,
        })
    )
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

// ---- the real binary ------------------------------------------------------------------------

struct Rustain {
    root: tempfile::TempDir,
    home: tempfile::TempDir,
    server: MockServer,
    workspace: PathBuf,
}

impl Rustain {
    async fn new(replies: &[&str], extra_config: &str) -> Self {
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let home = tempfile::tempdir_in(env!("HOME")).unwrap();
        let server = MockServer::start().await;
        let workspace = root.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(root.path().join("config")).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        private_dir(&home.path().join(".config"));
        private_dir(&home.path().join(".config/rustain"));
        private_dir(&home.path().join("data"));
        private_dir(&root.path().join("out"));
        let config = format!(
            "model = {MODEL:?}\n[provider.ollama]\nprovider_id = \"ollama\"\nmodel_id = {MODEL:?}\n\
             api_key_env = \"\"\nsupports_tools = true\ndiscover_models = false\n\
             base_url = {:?}\n{extra_config}",
            server.uri()
        );
        fs::write(root.path().join("config/config.toml"), config).unwrap();
        Mock::given(method("GET"))
            .and(path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
            .mount(&server)
            .await;
        for text in replies {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(reply(text), "application/x-ndjson"),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Self {
            root,
            home,
            server,
            workspace,
        }
    }

    fn data(&self) -> PathBuf {
        self.home.path().join("data")
    }

    fn out(&self, name: &str) -> PathBuf {
        self.root.path().join("out").join(name)
    }

    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("RUSTAIN_CONFIG_DIR", self.root.path().join("config"))
            .env("RUSTAIN_DATA_DIR", self.data())
            .env("TZ", "UTC")
            .current_dir(&self.workspace)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn run(&self, args: &[&str]) -> Output {
        tokio::time::timeout(Duration::from_secs(90), self.command(args).output())
            .await
            .expect("rustain did not exit")
            .expect("launch rustain")
    }

    async fn ask_new(&self) -> (Output, String) {
        let output = self
            .run(&["ask", &format!("Say the word {SENTINEL}")])
            .await;
        let session = any_session(&self.data());
        (output, session)
    }

    async fn export(&self, session: &str, task: &str, output: &Path) -> Output {
        self.run(&[
            "session",
            "work-record",
            "export",
            session,
            "--task",
            task,
            "--output",
            output.to_str().unwrap(),
        ])
        .await
    }

    /// The node key: the existing RAP identity store, created the way the daemon creates it.
    fn node_key(&self) -> (SigningKey, String) {
        let signer = IdentityKeyStore::new(self.data())
            .load_or_generate()
            .unwrap();
        let der = fs::read(self.data().join("peer-identity.pkcs8.der")).unwrap();
        let key = SigningKey::from_pkcs8_der(&der).unwrap();
        (key, signer.identity().peer_id.to_string())
    }
}

/// A verifier host: an empty home, no redirected paths, no provider, no store.
struct Host {
    home: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir_in(env!("HOME")).unwrap(),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        std::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
            .env_clear()
            .env("HOME", self.home.path())
            .current_dir(self.home.path())
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("launch rustain")
    }
}

struct Verdict {
    code: i32,
    doc: Value,
    raw: String,
}

impl Verdict {
    fn word(&self) -> &str {
        self.doc["verdict"].as_str().unwrap()
    }
}

fn verify_with(host: &Host, file: &Path, pin: Option<&str>) -> Verdict {
    let mut args = vec!["session", "work-record", "verify", file.to_str().unwrap()];
    if let Some(pin) = pin {
        args.extend(["--expect-peer", pin]);
    }
    args.push("--json");
    let output = host.run(&args);
    let raw = text(&output);
    Verdict {
        code: output.status.code().unwrap_or(-1),
        doc: serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("JSON on stdout ({e}): {raw}")),
        raw,
    }
}

// ---- files of the data root ---------------------------------------------------------------

fn any_session(data: &Path) -> String {
    let mut ids = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if name == "work-record" {
                    if let Some(id) = path.parent().and_then(Path::file_name) {
                        out.push(id.to_string_lossy().into_owned());
                    }
                } else if !name.starts_with('.') {
                    walk(&path, out);
                }
            }
        }
    }
    walk(data, &mut ids);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 1, "one session: {ids:?}");
    ids.remove(0)
}

/// The id of the one session `ask` created when no record was made for it.
fn session_without_records(data: &Path) -> String {
    let mut ids = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<String>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if path.join("conversation.json").exists() {
                    out.push(name);
                } else if !name.starts_with('.') {
                    walk(&path, out);
                }
            } else if let Some(id) = name.strip_suffix(".meta.json") {
                out.push(id.to_owned());
            }
        }
    }
    walk(data, &mut ids);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 1, "one session: {ids:?}");
    ids.remove(0)
}

fn record_dir(data: &Path, session: &str) -> PathBuf {
    fn walk(dir: &Path, session: &str) -> Option<PathBuf> {
        for entry in fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                if path.file_name().is_some_and(|n| n == "work-record")
                    && path
                        .parent()
                        .and_then(Path::file_name)
                        .is_some_and(|n| n == session)
                {
                    return Some(path);
                }
                if let Some(found) = walk(&path, session) {
                    return Some(found);
                }
            }
        }
        None
    }
    walk(data, session).expect("the session's record directory")
}

fn record_files(data: &Path, session: &str) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(record_dir(data, session))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    files.sort();
    files
}

fn task_of(file: &Path) -> String {
    file.file_stem().unwrap().to_string_lossy().into_owned()
}

fn plant(data: &Path, session: &str, file_task: &str, bytes: &[u8]) {
    let file = record_dir(data, session).join(format!("{file_task}.jsonl"));
    fs::write(&file, bytes).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Every file under `dir` with its bytes, to prove a failed command changed nothing.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => walk(&path, out),
                Ok(t) if t.is_file() => {
                    // The binary's own daily log grows with every run.
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("rustain.log")
                    {
                        continue;
                    }
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
                Ok(_) => {
                    out.insert(path, b"<not a regular file>".to_vec());
                }
                Err(_) => {}
            }
        }
    }
    walk(dir, &mut out);
    out
}

// ---- hand-made records (scripted upstream setup) --------------------------------------------

fn begin_body(name: &str) -> wr::Body {
    wr::Body::Begin(wr::BeginBody {
        agent: wr::Agent {
            id: "rustain".into(),
            surface: wr::Surface::Ask,
            parent_task: None,
        },
        model: model_ref(name),
        mode: wr::Mode::Normal,
        authority: None,
        sandbox: wr::SandboxSnapshot {
            policy: wr::PolicyClass::Permissive,
            network: true,
            backend: "noop".into(),
            enforcing: false,
            off: true,
            roots: vec![],
            read_only: vec![],
        },
        hooks: wr::HooksState::NotInstalled,
    })
}

fn model_ref(name: &str) -> wr::ModelRef {
    wr::ModelRef {
        provider: name.into(),
        model: name.into(),
        tier: wr::Tier::Flagship,
    }
}

fn end_body(outcome: wr::EndOutcome, gaps: Vec<wr::Gap>) -> wr::EndBody {
    wr::EndBody {
        outcome,
        complete: gaps.is_empty(),
        gaps,
        totals: wr::Totals::default(),
        authority: None,
    }
}

/// `begin`, `models` model frames and, if given, `end`.
fn planted_record(task: &str, name: &str, models: u32, end: Option<wr::EndBody>) -> Vec<u8> {
    let mut chain = wr::Chain::new(wr::H16::new(task.to_owned()).unwrap());
    let mut bytes = chain.encode(1, &begin_body(name)).unwrap();
    for call in 0..models {
        bytes.extend(
            chain
                .encode(
                    2,
                    &wr::Body::Model(wr::ModelBody {
                        model: model_ref(name),
                        call,
                    }),
                )
                .unwrap(),
        );
    }
    if let Some(end) = end {
        bytes.extend(chain.encode(3, &wr::Body::End(end)).unwrap());
    }
    bytes
}

fn ended(task: &str, name: &str, models: u32) -> Vec<u8> {
    planted_record(
        task,
        name,
        models,
        Some(end_body(wr::EndOutcome::Completed, vec![])),
    )
}

fn fresh_task(n: u8) -> String {
    format!("{n:032x}")
}

// ---- the independent oracle ----------------------------------------------------------------

fn lines(bytes: &[u8]) -> Vec<Vec<u8>> {
    assert!(bytes.ends_with(b"\n"));
    bytes[..bytes.len() - 1]
        .split(|b| *b == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

fn join(lines: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

fn digest_hex(line: &[u8]) -> String {
    hex::encode(Sha256::digest(line))
}

fn peer_of(key: &VerifyingKey) -> String {
    let mut multihash = vec![0x12u8, 0x20];
    multihash.extend_from_slice(&Sha256::digest(key.to_bytes()));
    hex::encode(multihash)
}

/// `S`: the compact sorted-key JSON of the seal with `signature: null` (or a given signature).
fn oracle_seal(
    task: &str,
    seq: usize,
    at_ms: i64,
    head: &str,
    signer: &str,
    signature: Option<&str>,
) -> Vec<u8> {
    let mut seal: BTreeMap<&str, Value> = BTreeMap::new();
    seal.insert("v", json!(1));
    seal.insert("seq", json!(seq));
    seal.insert("task", json!(task));
    seal.insert("at_ms", json!(at_ms));
    seal.insert("kind", json!("seal"));
    seal.insert("prev", json!(head));
    seal.insert("alg", json!("sha256"));
    seal.insert("head", json!(head));
    seal.insert("signature", json!(signature));
    seal.insert("signer", json!(signer));
    serde_json::to_vec(&seal).unwrap()
}

fn oracle_preimage(domain: &[u8], seal: &[u8]) -> Vec<u8> {
    let mut out = domain.to_vec();
    out.push(1);
    out.extend_from_slice(&(seal.len() as u64).to_be_bytes());
    out.extend_from_slice(seal);
    out
}

/// A receipt for `prefix` (an ended record), signed by `key` over `domain`.
fn oracle_receipt(prefix: &[u8], key: &SigningKey, domain: &[u8]) -> Vec<u8> {
    let data = lines(prefix);
    let end: Value = serde_json::from_slice(data.last().unwrap()).unwrap();
    let task = end["task"].as_str().unwrap().to_owned();
    let at_ms = end["at_ms"].as_i64().unwrap();
    let head = digest_hex(data.last().unwrap());
    let signer = hex::encode(key.verifying_key().to_bytes());
    let unsigned = oracle_seal(&task, data.len(), at_ms, &head, &signer, None);
    let signature = key.sign(&oracle_preimage(domain, &unsigned));
    let mut out = prefix.to_vec();
    out.extend(oracle_seal(
        &task,
        data.len(),
        at_ms,
        &head,
        &signer,
        Some(&hex::encode(signature.to_bytes())),
    ));
    out.push(b'\n');
    out
}

/// Checks a receipt the way an independent implementation of the ADR would.
fn oracle_verifies(receipt: &[u8], pin: &str) -> bool {
    let all = lines(receipt);
    let (seal, data) = all.split_last().unwrap();
    let seal: Value = serde_json::from_slice(seal).unwrap();
    let Some(signer) = seal["signer"].as_str() else {
        return false;
    };
    let key = VerifyingKey::from_bytes(&hex::decode(signer).unwrap().try_into().unwrap()).unwrap();
    if peer_of(&key) != pin {
        return false;
    }
    let head = digest_hex(data.last().unwrap());
    if seal["head"] != head || seal["prev"] != head {
        return false;
    }
    let unsigned = oracle_seal(
        seal["task"].as_str().unwrap(),
        data.len(),
        seal["at_ms"].as_i64().unwrap(),
        &head,
        signer,
        None,
    );
    let signature = ed25519_dalek::Signature::from_bytes(
        &hex::decode(seal["signature"].as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap(),
    );
    key.verify(&oracle_preimage(DOMAIN, &unsigned), &signature)
        .is_ok()
}

// ---- a real export -------------------------------------------------------------------------

struct Fixture {
    key_before: Vec<u8>,
    rustain: Rustain,
    session: String,
    task: String,
    key: SigningKey,
    peer: String,
    receipt_path: PathBuf,
    receipt: Vec<u8>,
    source: Vec<u8>,
}

async fn fixture() -> Fixture {
    let rustain = Rustain::new(&["the word"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let (key, peer) = rustain.node_key();
    let source_file = record_files(&rustain.data(), &session).remove(0);
    let task = task_of(&source_file);
    // The original source and key bytes are captured before the export touches anything.
    let source = fs::read(&source_file).unwrap();
    let key_before = fs::read(rustain.data().join("peer-identity.pkcs8.der")).unwrap();
    let receipt_path = rustain.out("good.receipt");
    // Linux publishes through the shipped `export`; a host whose export is refused signs the
    // same bytes through the library instead, so the verification tests stay portable.
    #[cfg(target_os = "linux")]
    {
        let exported = rustain.export(&session, &task, &receipt_path).await;
        assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let signer = IdentityKeyStore::new(rustain.data())
            .load_or_generate()
            .unwrap();
        let signed =
            rustain::adapters::rap::work_receipt::export_receipt(&signer, &source, &task).unwrap();
        fs::write(&receipt_path, signed).unwrap();
    }
    assert_eq!(
        fs::read(&source_file).unwrap(),
        source,
        "export left the source alone"
    );
    Fixture {
        receipt: fs::read(&receipt_path).unwrap(),
        source,
        key_before,
        rustain,
        session,
        task,
        key,
        peer,
        receipt_path,
    }
}

impl Fixture {
    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.rustain.out(name);
        fs::write(&path, bytes).unwrap();
        path
    }

    /// Verify `bytes` against the node's pin, on a clean verifier host.
    fn verdict(&self, name: &str, bytes: &[u8], pin: Option<&str>) -> Verdict {
        let file = self.write(name, bytes);
        verify_with(&Host::new(), &file, pin)
    }

    fn assert_refused(&self, name: &str, bytes: &[u8], words: &[&str]) {
        let got = self.verdict(name, bytes, Some(&self.peer));
        assert_eq!(got.code, 1, "{name}: {}", got.raw);
        assert!(
            words.contains(&got.word()),
            "{name}: verdict {:?} not in {words:?}: {}",
            got.word(),
            got.raw
        );
        assert_ne!(got.word(), "verified");
    }
}

fn bump_at_ms(line: &[u8]) -> Vec<u8> {
    let text = String::from_utf8(line.to_vec()).unwrap();
    let at = text.find("\"at_ms\":").unwrap() + "\"at_ms\":".len();
    let end = at + text[at..].find(|c: char| !c.is_ascii_digit()).unwrap();
    let n: i64 = text[at..end].parse().unwrap();
    format!("{}{}{}", &text[..at], n + 1, &text[end..]).into_bytes()
}

fn replace_once(line: &[u8], from: &str, to: &str) -> Vec<u8> {
    let text = String::from_utf8(line.to_vec()).unwrap();
    assert!(text.contains(from), "{from} not in {text}");
    text.replacen(from, to, 1).into_bytes()
}

fn seal_field(seal: &[u8], key: &str) -> String {
    let v: Value = serde_json::from_slice(seal).unwrap();
    v[key].as_str().unwrap().to_owned()
}

// ===========================================================================================
// AC1 — portable signed export
// ===========================================================================================

#[tokio::test]
async fn export_preserves_exact_ask_bytes_and_uses_the_existing_node() {
    let f = fixture().await;
    let key_file = f.rustain.data().join("peer-identity.pkcs8.der");
    // The receipt is the stored bytes (as captured before the export), then exactly one seal.
    assert!(
        f.receipt.starts_with(&f.source),
        "the prefix is the stored bytes"
    );
    let seal_line = &f.receipt[f.source.len()..];
    assert!(seal_line.ends_with(b"\n"));
    assert_eq!(seal_line.iter().filter(|b| **b == b'\n').count(), 1);
    let seal: Value = serde_json::from_slice(&seal_line[..seal_line.len() - 1]).unwrap();
    let data = lines(&f.source);
    assert_eq!(seal["kind"], "seal");
    assert_eq!(seal["alg"], "sha256");
    assert_eq!(seal["v"], 1);
    assert_eq!(seal["seq"], data.len());
    assert_eq!(seal["task"], f.task);
    let end: Value = serde_json::from_slice(data.last().unwrap()).unwrap();
    assert_eq!(
        seal["at_ms"], end["at_ms"],
        "the end's time, not a signing time"
    );
    let head = digest_hex(data.last().unwrap());
    assert_eq!((&seal["head"], &seal["prev"]), (&json!(head), &json!(head)));
    // The signer is the existing node, named by its public key and by the multihash PeerId.
    let public = hex::encode(f.key.verifying_key().to_bytes());
    assert_eq!(seal["signer"], public);
    assert_eq!(peer_of(&f.key.verifying_key()), f.peer);
    // The independent transcript check accepts it, and rejects it under another pin.
    assert!(oracle_verifies(&f.receipt, &f.peer));
    assert!(!oracle_verifies(
        &f.receipt,
        &peer_of(&SigningKey::from_bytes(&[7; 32]).verifying_key())
    ));
    // The canonical seal line is exactly the sorted-key compact form of its own fields.
    let unsigned = oracle_seal(
        &f.task,
        data.len(),
        end["at_ms"].as_i64().unwrap(),
        &head,
        &public,
        None,
    );
    let signed = oracle_seal(
        &f.task,
        data.len(),
        end["at_ms"].as_i64().unwrap(),
        &head,
        &public,
        seal["signature"].as_str(),
    );
    assert_eq!(&seal_line[..seal_line.len() - 1], signed.as_slice());
    assert!(unsigned.windows(16).any(|w| w == b"\"signature\":null"));
    // Private output, the source and key untouched.
    let mode = fs::metadata(&f.receipt_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let source_file = record_files(&f.rustain.data(), &f.session).remove(0);
    assert_eq!(fs::read(source_file).unwrap(), f.source);
    assert_eq!(fs::read(&key_file).unwrap(), f.key_before);
    // The recipient's pinned verification agrees.
    let got = f.verdict("again.receipt", &f.receipt, Some(&f.peer));
    assert_eq!((got.code, got.word()), (0, "verified"), "{}", got.raw);
    assert_eq!(got.doc["task"], f.task);
    assert_eq!(got.doc["head"], head);
    assert_eq!(got.doc["signer"], f.peer);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn non_ascii_stored_bytes_are_copied_exactly() {
    let f = fixture().await;
    let task = fresh_task(0x24);
    let source = ended(&task, "modèle-✓-ÿ", 2);
    plant(&f.rustain.data(), &f.session, &task, &source);
    let out = f.rustain.out("nonascii.receipt");
    let output = f.rustain.export(&f.session, &task, &out).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let receipt = fs::read(&out).unwrap();
    assert!(receipt.starts_with(&source));
    assert!(oracle_verifies(&receipt, &f.peer));
}

// ===========================================================================================
// AC2 — offline verification, repeated, with recorded gaps kept
// ===========================================================================================

fn listing(dir: &Path) -> BTreeMap<PathBuf, (u64, i64, u32)> {
    let mut out = BTreeMap::new();
    fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, (u64, i64, u32)>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for entry in read.flatten() {
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            out.insert(entry.path(), (meta.len(), meta.mtime(), meta.mode()));
            if meta.is_dir() {
                walk(&entry.path(), out);
            }
        }
    }
    walk(dir, &mut out);
    out
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn clean_offline_host_verifies_twice_and_keeps_recorded_gaps() {
    let f = fixture().await;
    // A failed, incomplete task with recorded gaps, planted and exported through the CLI.
    let task = fresh_task(0x30);
    let source = planted_record(
        &task,
        "gappy",
        1,
        Some(end_body(
            wr::EndOutcome::Failed,
            vec![wr::Gap::Capped, wr::Gap::UnattributedRows],
        )),
    );
    plant(&f.rustain.data(), &f.session, &task, &source);
    let out = f.rustain.out("gappy.receipt");
    let exported = f.rustain.export(&f.session, &task, &out).await;
    assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));

    // The verifier host: an empty home, no redirected log or config paths, no store, no key.
    let host = Host::new();
    assert!(listing(host.home.path()).is_empty());
    for file in [&f.receipt_path, &out] {
        let first = host.run(&[
            "session",
            "work-record",
            "verify",
            file.to_str().unwrap(),
            "--expect-peer",
            &f.peer,
        ]);
        let second = host.run(&[
            "session",
            "work-record",
            "verify",
            file.to_str().unwrap(),
            "--expect-peer",
            &f.peer,
        ]);
        assert_eq!(first.status.code(), Some(0), "{}", text(&first));
        assert_eq!(first.stdout, second.stdout, "two runs agree");
        assert_eq!(second.status.code(), Some(0));
        assert!(
            listing(host.home.path()).is_empty(),
            "nothing created: {:?}",
            listing(host.home.path())
        );
    }
    let good = verify_with(&host, &f.receipt_path, Some(&f.peer));
    assert_eq!((good.code, good.word()), (0, "verified"));
    assert_eq!(good.doc["outcome"], "completed");
    assert_eq!(good.doc["complete"], true);
    assert_eq!(good.doc["gaps"], json!([]));
    let gappy = verify_with(&host, &out, Some(&f.peer));
    assert_eq!((gappy.code, gappy.word()), (0, "verified"), "{}", gappy.raw);
    assert_eq!(gappy.doc["task"], task);
    assert_eq!(
        gappy.doc["outcome"], "failed",
        "signing never makes it successful"
    );
    assert_eq!(gappy.doc["complete"], false);
    assert_eq!(gappy.doc["gaps"], json!(["capped", "unattributed_rows"]));
    assert_eq!(gappy.doc["signer"], f.peer);
    // The terminal form says the same, in separate lines.
    let terminal = host.run(&[
        "session",
        "work-record",
        "verify",
        out.to_str().unwrap(),
        "--expect-peer",
        &f.peer,
    ]);
    let shown = text(&terminal);
    for needle in [
        "verdict: verified",
        "recorded outcome: failed",
        "recorded complete: false",
        "recorded gaps: capped, unattributed_rows",
    ] {
        assert!(shown.contains(needle), "{needle} in {shown}");
    }
    assert!(listing(host.home.path()).is_empty());

    // An unrelated invalid local profile that ordinary startup rejects does not matter.
    let broken = Host::new();
    private_dir(&broken.home.path().join(".config"));
    private_dir(&broken.home.path().join(".config/rustain"));
    fs::write(
        broken.home.path().join(".config/rustain/config.toml"),
        "this is = [not toml\n",
    )
    .unwrap();
    let control = broken.run(&["session", "list"]);
    assert_ne!(
        control.status.code(),
        Some(0),
        "the broken profile must really break ordinary startup: {}",
        text(&control)
    );
    let before = listing(broken.home.path());
    let pinned = verify_with(&broken, &f.receipt_path, Some(&f.peer));
    assert_eq!(
        (pinned.code, pinned.word()),
        (0, "verified"),
        "{}",
        pinned.raw
    );
    assert_eq!(listing(broken.home.path()), before);
}

// ===========================================================================================
// AC3 — edits are detected throughout
// ===========================================================================================

#[tokio::test]
async fn edits_and_rechained_prefixes_never_verify() {
    let f = fixture().await;
    // Positive control: the untouched copy verifies with the same key.
    let control = f.verdict("control.receipt", &f.receipt, Some(&f.peer));
    assert_eq!(
        (control.code, control.word()),
        (0, "verified"),
        "{}",
        control.raw
    );

    let all = lines(&f.receipt);
    let n = all.len() - 1; // data frames
    assert!(n >= 3, "a real ask records begin, something, end: {n}");
    let end_at = n - 1;
    let seal = all[n].clone();

    // A rechained prefix: edit a frame, rewrite every downstream `prev`, keep the old seal.
    for at in [0usize, 1] {
        let mut prefix = all[..n].to_vec();
        prefix[at] = bump_at_ms(&all[at]);
        for j in at + 1..n {
            let old_prev = {
                let v: Value = serde_json::from_slice(&all[j]).unwrap();
                v["prev"].as_str().unwrap().to_owned()
            };
            let new_prev = digest_hex(&prefix[j - 1]);
            prefix[j] = replace_once(&all[j], &old_prev, &new_prev);
        }
        // The prefix is internally consistent now; only the seal's head disagrees.
        wr::read(&join(&prefix)).expect("the rechained prefix is a valid record");
        let mut kept = prefix.clone();
        kept.push(seal.clone());
        f.assert_refused(
            &format!("rechained-{at}.receipt"),
            &join(&kept),
            &["chain_broken"],
        );
        // Re-pointing the seal's head at the new end, but keeping the old signature.
        let new_head = digest_hex(&prefix[end_at]);
        let old_head = seal_field(&seal, "head");
        let mut resealed = prefix.clone();
        resealed.push(replace_all(&seal, &old_head, &new_head));
        f.assert_refused(
            &format!("rechained-resealed-{at}.receipt"),
            &join(&resealed),
            &["bad_signature"],
        );
    }

    // Edits at the beginning, middle and end (valid JSON, downstream links untouched).
    for (name, at) in [("middle", 1usize), ("begin", 0), ("end", end_at)] {
        let mut edited = all.clone();
        edited[at] = bump_at_ms(&all[at]);
        f.assert_refused(
            &format!("edit-{name}.receipt"),
            &join(&edited),
            &["chain_broken", "malformed"],
        );
    }
    // The first line edited with insignificant whitespace is still an edit.
    let mut spaced = all.clone();
    spaced[0] = replace_once(&all[0], "{", "{ ");
    f.assert_refused("whitespace.receipt", &join(&spaced), &["chain_broken"]);
    let mut spaced_end = all.clone();
    spaced_end[end_at] = replace_once(&all[end_at], "{", "{ ");
    f.assert_refused(
        "whitespace-end.receipt",
        &join(&spaced_end),
        &["chain_broken"],
    );

    // Replaced seal fields, each alone and in its canonical position.
    let signer = seal_field(&seal, "signer");
    let signature = seal_field(&seal, "signature");
    let other_key = SigningKey::from_bytes(&[9; 32]);
    let flipped_signature = {
        let mut s = signature.clone().into_bytes();
        s[0] = if s[0] == b'0' { b'1' } else { b'0' };
        String::from_utf8(s).unwrap()
    };
    for (name, from, to, words) in [
        (
            "signature",
            signature.clone(),
            flipped_signature,
            vec!["bad_signature"],
        ),
        (
            "signer",
            signer.clone(),
            hex::encode(other_key.verifying_key().to_bytes()),
            vec!["bad_signature"],
        ),
        (
            "head",
            seal_field(&seal, "head"),
            "0".repeat(64),
            vec!["chain_broken"],
        ),
    ] {
        let mut edited = all.clone();
        edited[n] = replace_all(&seal, &from, &to);
        f.assert_refused(&format!("seal-{name}.receipt"), &join(&edited), &words);
    }
    for (name, from, to) in [
        (
            "task",
            format!("\"task\":\"{}\"", f.task),
            format!("\"task\":\"{}\"", "1".repeat(32)),
        ),
        ("seq", format!("\"seq\":{n}"), format!("\"seq\":{}", n + 1)),
        ("v", "\"v\":1".to_owned(), "\"v\":2".to_owned()),
        (
            "alg",
            "\"alg\":\"sha256\"".to_owned(),
            "\"alg\":\"sha512\"".to_owned(),
        ),
        (
            "kind",
            "\"kind\":\"seal\"".to_owned(),
            "\"kind\":\"sealed\"".to_owned(),
        ),
    ] {
        let mut edited = all.clone();
        edited[n] = replace_once(&seal, &from, &to);
        f.assert_refused(
            &format!("seal-{name}.receipt"),
            &join(&edited),
            &["malformed", "unsupported"],
        );
    }
    // Duplicate keys in a data frame and in the seal.
    let mut dup_data = all.clone();
    dup_data[1] = replace_once(&all[1], "\"v\":1", "\"v\":1,\"v\":1");
    f.assert_refused("dup-data.receipt", &join(&dup_data), &["malformed"]);
    let mut dup_seal = all.clone();
    dup_seal[n] = replace_once(&seal, "\"v\":1", "\"v\":1,\"v\":1");
    f.assert_refused("dup-seal.receipt", &join(&dup_seal), &["malformed"]);
    // Reordered and dropped frames.
    let mut swapped = all.clone();
    swapped.swap(0, 1);
    f.assert_refused(
        "swapped.receipt",
        &join(&swapped),
        &["malformed", "chain_broken"],
    );
    let mut dropped = all.clone();
    dropped.remove(1);
    f.assert_refused(
        "dropped.receipt",
        &join(&dropped),
        &["malformed", "chain_broken"],
    );
    // An extra seal, appended bytes, a torn tail, a blank line.
    let mut twice = f.receipt.clone();
    twice.extend_from_slice(&seal);
    twice.push(b'\n');
    f.assert_refused("two-seals.receipt", &twice, &["malformed"]);
    let mut appended = f.receipt.clone();
    appended.extend_from_slice(b"appended\n");
    f.assert_refused("appended.receipt", &appended, &["malformed"]);
    let mut blank = f.receipt.clone();
    blank.push(b'\n');
    f.assert_refused("blank.receipt", &blank, &["malformed"]);
    let mut torn = f.receipt.clone();
    torn.pop();
    f.assert_refused("torn.receipt", &torn, &["torn"]);
    let mut cut = f.receipt.clone();
    cut.truncate(cut.len() - 40);
    f.assert_refused("cut.receipt", &cut, &["torn"]);
    // An unsupported format version in a data frame.
    let mut newer = all.clone();
    newer[0] = replace_once(&all[0], "\"v\":1", "\"v\":2");
    f.assert_refused("newer.receipt", &join(&newer), &["unsupported"]);
    // A seal without data.
    f.assert_refused(
        "seal-only.receipt",
        &join(std::slice::from_ref(&seal)),
        &["malformed"],
    );
    // Replaced with a different genuine receipt: that verifies, and is not corruption; the
    // reported task and head are what tell the two apart.
    let other_task = fresh_task(0x77);
    let other_source = ended(&other_task, "other", 1);
    let other = oracle_receipt(&other_source, &f.key, DOMAIN);
    let swapped_in = f.verdict("other-genuine.receipt", &other, Some(&f.peer));
    assert_eq!((swapped_in.code, swapped_in.word()), (0, "verified"));
    assert_eq!(swapped_in.doc["task"], other_task);
    assert_ne!(swapped_in.doc["head"], control.doc["head"]);
}

fn replace_all(line: &[u8], from: &str, to: &str) -> Vec<u8> {
    String::from_utf8(line.to_vec())
        .unwrap()
        .replace(from, to)
        .into_bytes()
}

#[tokio::test]
async fn noncanonical_seal_bytes_fail_pinned_verify() {
    let f = fixture().await;
    let all = lines(&f.receipt);
    let n = all.len() - 1;
    let seal: Value = serde_json::from_slice(&all[n]).unwrap();
    // The same fields and signature, written in the order v1 frames are written in.
    let reordered = format!(
        "{{\"v\":{},\"seq\":{},\"task\":{},\"at_ms\":{},\"kind\":\"seal\",\"prev\":{},\"alg\":\"sha256\",\"head\":{},\"signature\":{},\"signer\":{}}}",
        seal["v"],
        seal["seq"],
        seal["task"],
        seal["at_ms"],
        seal["prev"],
        seal["head"],
        seal["signature"],
        seal["signer"]
    );
    let spaced = String::from_utf8(all[n].clone())
        .unwrap()
        .replace("\":", "\": ")
        .replace(",\"", ", \"");
    for (name, line) in [("reordered", reordered), ("spaced", spaced)] {
        assert_ne!(
            line.as_bytes(),
            all[n].as_slice(),
            "{name} differs only in bytes"
        );
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed, seal, "{name}: identical JSON content");
        let mut edited = all.clone();
        edited[n] = line.into_bytes();
        f.assert_refused(
            &format!("{name}.receipt"),
            &join(&edited),
            &["noncanonical_seal"],
        );
    }
    let control = f.verdict("original.receipt", &f.receipt, Some(&f.peer));
    assert_eq!((control.code, control.word()), (0, "verified"));
}

#[tokio::test]
async fn wrong_domain_signature_has_no_fallback() {
    let f = fixture().await;
    // Positive control: the same construction with the right domain verifies.
    let right = oracle_receipt(&f.source, &f.key, DOMAIN);
    let ok = f.verdict("right.receipt", &right, Some(&f.peer));
    assert_eq!((ok.code, ok.word()), (0, "verified"), "{}", ok.raw);
    // The same key, the same transcript contents, another domain tag.
    let wrong = oracle_receipt(&f.source, &f.key, WRONG_DOMAIN);
    assert_eq!(
        lines(&wrong).last().map(|l| l.len()),
        lines(&right).last().map(|l| l.len()),
        "otherwise identical"
    );
    let bad = f.verdict("wrong.receipt", &wrong, Some(&f.peer));
    assert_eq!((bad.code, bad.word()), (1, "bad_signature"), "{}", bad.raw);
    let unpinned = f.verdict("wrong-unpinned.receipt", &wrong, None);
    assert_eq!((unpinned.code, unpinned.word()), (1, "bad_signature"));
}

// ===========================================================================================
// AC4 — unsigned is not invalid and not proof
// ===========================================================================================

#[cfg(target_os = "linux")]
#[tokio::test]
async fn legacy_unsigned_stripped_bad_and_unpinned_are_distinct() {
    let f = fixture().await;
    let host = Host::new();
    // A valid export by a second real node against the first node's pin.
    let second = Rustain::new(&["second"], "").await;
    let (output, second_session) = second.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let (_, second_peer) = second.node_key();
    assert_ne!(second_peer, f.peer);
    let second_task = task_of(&record_files(&second.data(), &second_session).remove(0));
    let second_out = second.out("second.receipt");
    let exported = second
        .export(&second_session, &second_task, &second_out)
        .await;
    assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));
    let under_first = verify_with(&host, &second_out, Some(&f.peer));
    assert_eq!(
        (under_first.code, under_first.word()),
        (1, "peer_mismatch"),
        "{}",
        under_first.raw
    );
    let under_second = verify_with(&host, &second_out, Some(&second_peer));
    assert_eq!((under_second.code, under_second.word()), (0, "verified"));
    // The genuine original: inspected by the 24.3 command, `unsigned` for verify.
    let shown = f
        .rustain
        .run(&["session", "work-record", &f.session, "--task", &f.task])
        .await;
    assert_eq!(shown.status.code(), Some(0), "{}", text(&shown));
    let original = f.write("original.jsonl", &f.source);
    let unsigned = verify_with(&host, &original, Some(&f.peer));
    assert_eq!(
        (unsigned.code, unsigned.word()),
        (1, "unsigned"),
        "{}",
        unsigned.raw
    );
    assert_eq!(
        unsigned.doc["outcome"], "completed",
        "ended, reported separately"
    );
    assert_ne!(unsigned.doc["open"], true);
    // Stripped: only the whole seal removed from a signed export.
    let stripped_bytes = f.receipt[..f.source.len()].to_vec();
    assert_eq!(stripped_bytes, f.source);
    let stripped = verify_with(
        &host,
        &f.write("stripped.receipt", &stripped_bytes),
        Some(&f.peer),
    );
    assert_eq!(
        (stripped.code, stripped.word()),
        (1, "unsigned"),
        "{}",
        stripped.raw
    );
    // Open: a valid record whose task has no end.
    let open_task = fresh_task(0x41);
    let open_bytes = planted_record(&open_task, "open", 1, None);
    plant(&f.rustain.data(), &f.session, &open_task, &open_bytes);
    let shown_open = f
        .rustain
        .run(&["session", "work-record", &f.session, "--task", &open_task])
        .await;
    assert_eq!(shown_open.status.code(), Some(0), "{}", text(&shown_open));
    let open = verify_with(&host, &f.write("open.jsonl", &open_bytes), Some(&f.peer));
    assert_eq!((open.code, open.word()), (1, "unsigned"), "{}", open.raw);
    assert_eq!(open.doc["open"], true);
    // A present but invalid seal is an error, not unsigned.
    let all = lines(&f.receipt);
    let n = all.len() - 1;
    let signature = seal_field(&all[n], "signature");
    let mut bad_hex = all.clone();
    bad_hex[n] = replace_once(&all[n], &signature, &"z".repeat(128));
    let mut short = all.clone();
    short[n] = replace_once(&all[n], &signature, &signature[..100]);
    let mut null_sig = all.clone();
    null_sig[n] = replace_once(
        &all[n],
        &format!("\"signature\":\"{signature}\""),
        "\"signature\":null",
    );
    for (name, edited) in [
        ("bad-hex", bad_hex),
        ("short", short),
        ("null-sig", null_sig),
    ] {
        f.assert_refused(&format!("{name}.receipt"), &join(&edited), &["malformed"]);
    }
    let mut torn_seal = f.receipt.clone();
    torn_seal.truncate(torn_seal.len() - 10);
    f.assert_refused("torn-seal.receipt", &torn_seal, &["torn"]);
    // A wrong trusted peer and an unpinned file.
    let wrong_pin = peer_of(&SigningKey::from_bytes(&[3; 32]).verifying_key());
    let mismatch = f.verdict("mismatch.receipt", &f.receipt, Some(&wrong_pin));
    assert_eq!(
        (mismatch.code, mismatch.word()),
        (1, "peer_mismatch"),
        "{}",
        mismatch.raw
    );
    let untrusted = f.verdict("untrusted.receipt", &f.receipt, None);
    assert_eq!((untrusted.code, untrusted.word()), (1, "untrusted_signer"));
    assert_eq!(
        untrusted.doc["signer"], f.peer,
        "the candidate is shown, not trusted"
    );
    assert_eq!(untrusted.doc["signer_trusted"], false);
    // The matching pin is the one difference for the original.
    let matching = verify_with(&host, &f.receipt_path, Some(&f.peer));
    assert_eq!((matching.code, matching.word()), (0, "verified"));
    // A pin that is not a PeerId is refused without a verdict of success.
    let bad_pin = verify_with(&host, &f.receipt_path, Some("not-a-peer"));
    assert_eq!((bad_pin.code, bad_pin.word()), (1, "invalid_pin"));
}

#[tokio::test]
async fn pinned_invocation_rejects_seal_removal() {
    let f = fixture().await;
    let host = Host::new();
    let file = f.write("same-path.receipt", &f.receipt);
    let before = verify_with(&host, &file, Some(&f.peer));
    assert_eq!(
        (before.code, before.word()),
        (0, "verified"),
        "{}",
        before.raw
    );
    // Only the seal is removed; the path, pin, flags and verifier are the same.
    fs::write(&file, &f.receipt[..f.source.len()]).unwrap();
    let after = verify_with(&host, &file, Some(&f.peer));
    assert_eq!((after.code, after.word()), (1, "unsigned"), "{}", after.raw);
    assert_eq!(after.doc["signer_trusted"], false);
}

#[tokio::test]
async fn unpinned_verdict_follows_integrity_checks() {
    let f = fixture().await;
    let all = lines(&f.receipt);
    let n = all.len() - 1;
    let intact = f.verdict("u-intact.receipt", &f.receipt, None);
    assert_eq!(
        (intact.code, intact.word()),
        (1, "untrusted_signer"),
        "{}",
        intact.raw
    );
    // Damaged signature: still well formed hex of the right length.
    let signature = seal_field(&all[n], "signature");
    let mut damaged = all.clone();
    let swapped = format!(
        "{}{}",
        if signature.starts_with('0') { "1" } else { "0" },
        &signature[1..]
    );
    damaged[n] = replace_once(&all[n], &signature, &swapped);
    let bad = f.verdict("u-bad.receipt", &join(&damaged), None);
    assert_eq!((bad.code, bad.word()), (1, "bad_signature"), "{}", bad.raw);
    // Broken interior link.
    let mut broken = all.clone();
    broken[1] = bump_at_ms(&all[1]);
    let chain = f.verdict("u-chain.receipt", &join(&broken), None);
    assert_eq!(
        (chain.code, chain.word()),
        (1, "chain_broken"),
        "{}",
        chain.raw
    );
}

// ===========================================================================================
// AC5 — source and custody failures
// ===========================================================================================

fn assert_no_staging(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".rustain-receipt-"),
            "staging residue {name}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn export_refuses_bad_sources_keys_and_unsafe_destinations() {
    let f = fixture().await;
    let data = f.rustain.data();
    let key_file = data.join("peer-identity.pkcs8.der");
    let key_bytes = fs::read(&key_file).unwrap();
    let out_dir = f.rustain.root.path().join("out");

    // Plants and the tasks that name them.
    let open_task = fresh_task(0x51);
    plant(
        &data,
        &f.session,
        &open_task,
        &planted_record(&open_task, "o", 1, None),
    );
    let torn_task = fresh_task(0x52);
    let mut torn = ended(&torn_task, "t", 1);
    torn.pop();
    plant(&data, &f.session, &torn_task, &torn);
    let corrupt_task = fresh_task(0x53);
    plant(&data, &f.session, &corrupt_task, b"not json at all\n");
    let ambiguous_task = fresh_task(0x54);
    let ambiguous = {
        let mut all = lines(&ended(&ambiguous_task, "a", 1));
        let last = all.len() - 1;
        all[last] = replace_once(
            &all[last],
            "\"outcome\":\"completed\"",
            "\"outcome\":\"completed\",\"outcome\":\"failed\"",
        );
        join(&all)
    };
    plant(&data, &f.session, &ambiguous_task, &ambiguous);
    let sealed_task = fresh_task(0x55);
    let sealed = oracle_receipt(&ended(&sealed_task, "s", 1), &f.key, DOMAIN);
    plant(&data, &f.session, &sealed_task, &sealed);
    let wrong_name_task = fresh_task(0x56);
    plant(
        &data,
        &f.session,
        &wrong_name_task,
        &ended(&fresh_task(0x57), "w", 1),
    );
    let absent_task = fresh_task(0x58);
    let snapshot = tree(&data);

    let refuse = |label: &str, output: &Output, target: &Path| {
        assert_eq!(output.status.code(), Some(1), "{label}: {}", text(output));
        assert!(
            !text(output).trim().is_empty(),
            "{label}: a visible failure"
        );
        assert!(!target.exists(), "{label}: no receipt");
        assert_no_staging(target.parent().unwrap());
    };
    for (label, task) in [
        ("open", &open_task),
        ("torn", &torn_task),
        ("corrupt", &corrupt_task),
        ("ambiguous", &ambiguous_task),
        ("already sealed", &sealed_task),
        ("wrong task", &wrong_name_task),
        ("absent", &absent_task),
        ("not a task id", &"../../etc".to_owned()),
    ] {
        let out = f
            .rustain
            .out(&format!("{}.receipt", label.replace(' ', "-")));
        let output = f.rustain.export(&f.session, task, &out).await;
        refuse(label, &output, &out);
    }
    let out = f.rustain.out("no-session.receipt");
    let output = f.rustain.export("no-such-session", &f.task, &out).await;
    refuse("absent session", &output, &out);
    assert_eq!(tree(&data), snapshot, "no source, record or key changed");

    // A disabled recorder made no record: the session `ask` created has none, and an export
    // of any task of it fails and creates none.
    let off = Rustain::new(&["two"], "[work_record]\nenabled = false\n").await;
    let _ = off.node_key();
    let output = off.run(&["ask", "hello"]).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let off_session = session_without_records(&off.data());
    assert!(
        !tree(&off.data())
            .keys()
            .any(|p| p.components().any(|c| c.as_os_str() == "work-record")),
        "the disabled recorder wrote nothing"
    );
    let before_off = tree(&off.data());
    let off_out = off.out("off.receipt");
    let output = off.export(&off_session, &fresh_task(0x59), &off_out).await;
    refuse("recorder off", &output, &off_out);
    assert_eq!(
        tree(&off.data()),
        before_off,
        "the failed export created no record"
    );

    // Key custody: missing, malformed, insecure; nothing is generated or repaired.
    let key_out = f.rustain.out("keys.receipt");
    fs::remove_file(&key_file).unwrap();
    let output = f.rustain.export(&f.session, &f.task, &key_out).await;
    refuse("missing key", &output, &key_out);
    assert!(!key_file.exists(), "no key was generated for an export");
    fs::write(&key_file, b"garbage, not pkcs8").unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    let output = f.rustain.export(&f.session, &f.task, &key_out).await;
    refuse("malformed key", &output, &key_out);
    assert_eq!(fs::read(&key_file).unwrap(), b"garbage, not pkcs8");
    fs::write(&key_file, &key_bytes).unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o644)).unwrap();
    let output = f.rustain.export(&f.session, &f.task, &key_out).await;
    refuse("insecure key mode", &output, &key_out);
    assert_eq!(
        fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
        0o644,
        "the mode was not repaired"
    );
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();

    // Destinations: an existing file keeps its bytes and inode.
    let existing = f.rustain.out("existing.receipt");
    fs::write(&existing, b"precious").unwrap();
    let inode = fs::metadata(&existing).unwrap().ino();
    let output = f.rustain.export(&f.session, &f.task, &existing).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(fs::read(&existing).unwrap(), b"precious");
    assert_eq!(fs::metadata(&existing).unwrap().ino(), inode);
    // A symlink: to a file, and dangling; neither target is written, the link is kept.
    let target = f.rustain.out("link-target");
    fs::write(&target, b"target").unwrap();
    let link = f.rustain.out("link.receipt");
    symlink(&target, &link).unwrap();
    let output = f.rustain.export(&f.session, &f.task, &link).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert_eq!(fs::read(&target).unwrap(), b"target");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let dangling = f.rustain.out("dangling.receipt");
    let missing = f.rustain.out("dangling-target");
    symlink(&missing, &dangling).unwrap();
    let output = f.rustain.export(&f.session, &f.task, &dangling).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!missing.exists(), "a dangling link is not followed");
    // Paths that name no new file.
    for bad in [
        out_dir.to_str().unwrap().to_owned(),
        format!("{}/", out_dir.display()),
        format!("{}/.", out_dir.display()),
        format!("{}/..", out_dir.display()),
        format!("{}/no-dir/x.receipt", out_dir.display()),
    ] {
        let output = f.rustain.export(&f.session, &f.task, Path::new(&bad)).await;
        assert_eq!(output.status.code(), Some(1), "{bad}: {}", text(&output));
    }
    // The protected store, by its own name and through a symlink to it.
    let store = record_dir(&data, &f.session);
    let before_store = tree(store.parent().unwrap().parent().unwrap());
    let alias_dir = f.rustain.out("store-alias");
    symlink(&store, &alias_dir).unwrap();
    let session_alias = f.rustain.out("session-alias");
    symlink(store.parent().unwrap(), &session_alias).unwrap();
    for destination in [
        store.join("new.receipt"),
        alias_dir.join("new.receipt"),
        session_alias.join("new.receipt"),
        session_alias.join("work-record/new.receipt"),
    ] {
        let output = f.rustain.export(&f.session, &f.task, &destination).await;
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}: {}",
            destination.display(),
            text(&output)
        );
        assert!(!destination.exists());
    }
    assert_eq!(
        tree(store.parent().unwrap().parent().unwrap()),
        before_store,
        "nothing appeared in the store"
    );
    // A read-only destination directory: failed publication leaves nothing.
    if unsafe { libc::geteuid() } != 0 {
        let locked = f.rustain.root.path().join("locked");
        private_dir(&locked);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let output = f
            .rustain
            .export(&f.session, &f.task, &locked.join("x.receipt"))
            .await;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        assert_eq!(fs::read_dir(&locked).unwrap().count(), 0);
    }
    // Two exporters racing for one destination: exactly one complete, valid result.
    let race = f.rustain.out("race.receipt");
    let args: Vec<String> = [
        "session",
        "work-record",
        "export",
        &f.session,
        "--task",
        &f.task,
        "--output",
        race.to_str().unwrap(),
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (a, b) = tokio::join!(f.rustain.run(&refs), f.rustain.run(&refs));
    let successes = [&a, &b]
        .iter()
        .filter(|o| o.status.code() == Some(0))
        .count();
    assert_eq!(successes, 1, "{} / {}", text(&a), text(&b));
    let raced = fs::read(&race).unwrap();
    assert!(oracle_verifies(&raced, &f.peer));
    assert_no_staging(&out_dir);

    // Positive control: a new normal destination succeeds, with the same store and key.
    let fine = f.rustain.out("fine.receipt");
    let output = f.rustain.export(&f.session, &f.task, &fine).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    assert_eq!(
        fs::read(&fine).unwrap(),
        f.receipt,
        "the same bytes as the first export"
    );
    assert_eq!(
        fs::metadata(&fine).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_no_staging(&out_dir);
}

/// A second view of the protected store, established with a real bind mount. Host-conditional:
/// it needs `sudo -n mount --bind`, so it is `#[ignore]`d by default (Cargo then reports it as
/// ignored, never as a pass) and is run with `-- --ignored` on a capable host, where a setup
/// failure FAILS it. A listing or an ordinary symlink is not a substitute for it.
#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "needs a host that can bind mount (sudo -n mount --bind): run with --ignored"]
async fn new_leaf_via_protected_store_alias_is_refused() {
    let f = fixture().await;
    let store = record_dir(&f.rustain.data(), &f.session);
    let alias = f.rustain.root.path().join("bind-alias");
    private_dir(&alias);
    let sudo = |args: &[&str]| {
        std::process::Command::new("sudo")
            .arg("-n")
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    assert!(
        sudo(&[
            "mount",
            "--bind",
            store.to_str().unwrap(),
            alias.to_str().unwrap(),
        ]),
        "the bind mount could not be established: this host cannot run the witness"
    );
    struct Unmount(PathBuf);
    impl Drop for Unmount {
        fn drop(&mut self) {
            let _ = std::process::Command::new("sudo")
                .args(["-n", "umount"])
                .arg(&self.0)
                .status();
        }
    }
    let _guard = Unmount(alias.clone());
    refuse_new_leaf_through(&f, &store, &alias).await;
    // The positive control only after the alias is gone: while it is mounted the store address
    // itself refuses an overlapping mount before any export can succeed.
    assert!(sudo(&["umount", alias.to_str().unwrap()]));
    let fine = f.rustain.out("outside.receipt");
    let output = f.rustain.export(&f.session, &f.task, &fine).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

/// `alias` is a second view of the store directory `store`. Prove it, then export to a previously
/// absent leaf through it: refused, and the store sees no create or rename (staging names
/// included).
#[cfg(target_os = "linux")]
async fn refuse_new_leaf_through(f: &Fixture, store: &Path, alias: &Path) {
    let (a, b) = (fs::metadata(store).unwrap(), fs::metadata(alias).unwrap());
    assert_eq!(
        (a.dev(), a.ino()),
        (b.dev(), b.ino()),
        "the alias is the store"
    );
    let control = task_of(&record_files(&f.rustain.data(), &f.session).remove(0));
    assert!(alias.join(format!("{control}.jsonl")).exists());
    let watch = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(watch >= 0);
    let cstore = std::ffi::CString::new(store.to_str().unwrap()).unwrap();
    let mask = libc::IN_CREATE
        | libc::IN_MOVED_TO
        | libc::IN_MOVED_FROM
        | libc::IN_DELETE
        | libc::IN_ATTRIB;
    assert!(unsafe { libc::inotify_add_watch(watch, cstore.as_ptr(), mask) } >= 0);
    let before = tree(store.parent().unwrap());
    let leaf = alias.join("new-leaf.receipt");
    let output = f.rustain.export(&f.session, &f.task, &leaf).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    let mut buffer = [0u8; 4096];
    let read = unsafe { libc::read(watch, buffer.as_mut_ptr().cast(), buffer.len()) };
    unsafe { libc::close(watch) };
    assert!(
        read <= 0,
        "the store saw a create or rename event ({read} bytes)"
    );
    assert!(!store.join("new-leaf.receipt").exists());
    assert_eq!(tree(store.parent().unwrap()), before);
}

/// An equivalent second view that needs no privilege: the procfs `cwd` link of a process whose
/// working directory is the store. It is a magic link, not a path inside the store tree, so only
/// a comparison by device and inode (not by path prefix) refuses it. This is **not** the mount
/// witness above, which needs a host that can bind mount.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn new_leaf_via_procfs_cwd_view_of_the_store_is_refused() {
    let f = fixture().await;
    let store = record_dir(&f.rustain.data(), &f.session);
    let mut holder = std::process::Command::new("sleep")
        .arg("120")
        .current_dir(&store)
        .spawn()
        .unwrap();
    let alias = PathBuf::from(format!("/proc/{}/cwd", holder.id()));
    refuse_new_leaf_through(&f, &store, &alias).await;
    // The session directory, one level up, through the same kind of view.
    let session_dir = store.parent().unwrap().to_path_buf();
    let mut upper = std::process::Command::new("sleep")
        .arg("120")
        .current_dir(&session_dir)
        .spawn()
        .unwrap();
    let leaf = PathBuf::from(format!("/proc/{}/cwd/new-leaf.receipt", upper.id()));
    let output = f.rustain.export(&f.session, &f.task, &leaf).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!session_dir.join("new-leaf.receipt").exists());
    // P5: a protected descendant more than four levels deep, through the same kind of view.
    let deep = session_dir.join("a/b/c/d/e");
    fs::create_dir_all(&deep).unwrap();
    let mut far = std::process::Command::new("sleep")
        .arg("120")
        .current_dir(&deep)
        .spawn()
        .unwrap();
    let far_leaf = PathBuf::from(format!("/proc/{}/cwd/new-leaf.receipt", far.id()));
    let output = f.rustain.export(&f.session, &f.task, &far_leaf).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!deep.join("new-leaf.receipt").exists());
    let _ = far.kill();
    let _ = far.wait();
    fs::remove_dir_all(session_dir.join("a")).unwrap();
    let _ = holder.kill();
    let _ = upper.kill();
    let _ = holder.wait();
    let _ = upper.wait();
    // The positive control, with the same store and key.
    let fine = f.rustain.out("outside.receipt");
    let output = f.rustain.export(&f.session, &f.task, &fine).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

// ===========================================================================================
// Review round 1 (P1, P4, P8, P10, P11)
// ===========================================================================================

/// P1: nothing is written anywhere in the session-store namespace (the workspace bucket, a
/// sibling workspace's store, the version directory, the namespace root), and the store is still
/// readable afterwards: a stray entry in the active bucket would make `session list` fail.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn export_never_writes_into_the_store_namespace_and_the_store_stays_readable() {
    let f = fixture().await;
    let store = record_dir(&f.rustain.data(), &f.session);
    let sessions = store.parent().unwrap().parent().unwrap().to_path_buf();
    let bucket = sessions.parent().unwrap().to_path_buf();
    let version = bucket.parent().unwrap().to_path_buf();
    let namespace = version.parent().unwrap().to_path_buf();
    assert!(namespace.ends_with("session-stores"), "{namespace:?}");
    let sibling = version.join("0123456789abcdef-sibling-workspace");
    private_dir(&sibling.join("sessions"));
    let before = tree(&namespace);
    for dir in [
        &bucket,
        &sibling,
        &sibling.join("sessions"),
        &version,
        &namespace,
        &sessions,
    ] {
        let out = dir.join("new.receipt");
        let output = f.rustain.export(&f.session, &f.task, &out).await;
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}: {}",
            dir.display(),
            text(&output)
        );
        assert!(!out.exists(), "{}", dir.display());
    }
    assert_eq!(
        tree(&namespace),
        before,
        "nothing appeared in the namespace"
    );
    fs::remove_dir_all(&sibling).unwrap();
    let listed = f.rustain.run(&["session", "list"]).await;
    assert_eq!(listed.status.code(), Some(0), "{}", text(&listed));
}

/// P4: the key is opened once without following a link or blocking: a symlink to another valid
/// `0600` key and a `0600` FIFO are both refused, the FIFO without hanging.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn export_refuses_a_symlinked_or_piped_key_without_blocking() {
    let f = fixture().await;
    let key_file = f.rustain.data().join("peer-identity.pkcs8.der");
    let real = f.rustain.home.path().join("elsewhere-key.der");
    fs::rename(&key_file, &real).unwrap();
    symlink(&real, &key_file).unwrap();
    let out = f.rustain.out("symlink-key.receipt");
    let output = f.rustain.export(&f.session, &f.task, &out).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!out.exists());
    fs::remove_file(&key_file).unwrap();
    let c = std::ffi::CString::new(key_file.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let mut child = f
        .rustain
        .command(&[
            "session",
            "work-record",
            "export",
            &f.session,
            "--task",
            &f.task,
            "--output",
            f.rustain.out("fifo-key.receipt").to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let Ok(status) = tokio::time::timeout(Duration::from_secs(30), child.wait()).await else {
        let _ = child.kill().await;
        panic!("export blocked on a FIFO key");
    };
    assert_eq!(status.unwrap().code(), Some(1));
    assert!(!f.rustain.out("fifo-key.receipt").exists());
    // Restored, the same export succeeds.
    fs::remove_file(&key_file).unwrap();
    fs::rename(&real, &key_file).unwrap();
    let ok = f.rustain.out("restored-key.receipt");
    let output = f.rustain.export(&f.session, &f.task, &ok).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

/// P8: a damaged authority record that quotes a sentinel never reaches an export diagnostic.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_damaged_authority_record_is_not_echoed_by_export() {
    const SECRET: &str = "AUTHORITY-SENTINEL-P8-never-echoed";
    let f = fixture().await;
    fn find(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(read) = fs::read_dir(dir) else { return };
        for e in read.flatten() {
            let path = e.path();
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                find(&path, found);
            } else if path.to_string_lossy().ends_with(".auth.json") {
                found.push(path);
            }
        }
    }
    let mut files = Vec::new();
    find(&f.rustain.data(), &mut files);
    assert_eq!(files.len(), 1, "one authority record: {files:?}");
    fs::write(
        &files[0],
        format!("{{\"epoch\":\"e\",\"version\":\"{SECRET}\"}}"),
    )
    .unwrap();
    let out = f.rustain.out("authority.receipt");
    let output = f.rustain.export(&f.session, &f.task, &out).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!out.exists());
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            !contains(stream, SECRET.as_bytes()),
            "the record's text was echoed"
        );
    }
}

/// P10: a frame field over its declared v1 bound is refused on export and on verify, even in an
/// otherwise valid, chained, sub-4-KiB frame.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_field_over_its_v1_bound_is_neither_exported_nor_verified() {
    let f = fixture().await;
    let over = "x".repeat(129);
    let make = |task: &str, agent: &str| {
        let mut chain = wr::Chain::new(wr::H16::new(task.to_owned()).unwrap());
        let mut body = begin_body("m");
        if let wr::Body::Begin(b) = &mut body {
            b.agent.id = agent.to_owned();
        }
        let mut bytes = chain.encode(1, &body).unwrap();
        bytes.extend(
            chain
                .encode(
                    3,
                    &wr::Body::End(end_body(wr::EndOutcome::Completed, vec![])),
                )
                .unwrap(),
        );
        bytes
    };
    let bad_task = fresh_task(0x71);
    let bad = make(&bad_task, &over);
    plant(&f.rustain.data(), &f.session, &bad_task, &bad);
    let out = f.rustain.out("over-bound.receipt");
    let output = f.rustain.export(&f.session, &bad_task, &out).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!out.exists());
    // Genuinely signed by the node key, it still does not verify.
    let signed = oracle_receipt(&bad, &f.key, DOMAIN);
    f.assert_refused("over-bound-signed.receipt", &signed, &["malformed"]);
    // Control: exactly at the bound is fine.
    let ok_task = fresh_task(0x72);
    plant(
        &f.rustain.data(),
        &f.session,
        &ok_task,
        &make(&ok_task, &"x".repeat(128)),
    );
    let out = f.rustain.out("at-bound.receipt");
    let output = f.rustain.export(&f.session, &ok_task, &out).await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

/// P11: `--serve-a2a` is not a serve mode for `verify`: the combination is refused, with no verdict.
#[tokio::test]
async fn serve_a2a_with_verify_is_refused_and_prints_no_verdict() {
    let f = fixture().await;
    let host = Host::new();
    let output = host.run(&[
        "--serve-a2a=127.0.0.1:0",
        "session",
        "work-record",
        "verify",
        f.receipt_path.to_str().unwrap(),
        "--expect-peer",
        &f.peer,
    ]);
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(!text(&output).contains("verified"), "{}", text(&output));
}

// ===========================================================================================
// Review round 2 (R3, R7, R9)
// ===========================================================================================

/// R7: the standalone `authority` frame carries the same scope bound as `begin.authority`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_standalone_authority_frame_over_its_scope_bound_is_refused() {
    let f = fixture().await;
    let make = |task: &str, scope: String| {
        let mut chain = wr::Chain::new(wr::H16::new(task.to_owned()).unwrap());
        let mut bytes = chain.encode(1, &begin_body("m")).unwrap();
        bytes.extend(
            chain
                .encode(
                    2,
                    &wr::Body::Authority(wr::AuthorityBody {
                        authority: Some(wr::AuthoritySnapshot {
                            token: wr::H32::from_bytes(&[1; 32]),
                            parent_token: None,
                            capabilities: 0,
                            scope,
                            constraint: wr::Constraint {
                                allowed: 0,
                                max_depth: 0,
                                max_subset: 0,
                            },
                            budget: wr::BudgetAmount::default(),
                            not_after_ms: None,
                            uses_limit: None,
                            issuer: None,
                        }),
                    }),
                )
                .unwrap(),
        );
        bytes.extend(
            chain
                .encode(
                    3,
                    &wr::Body::End(end_body(wr::EndOutcome::Completed, vec![])),
                )
                .unwrap(),
        );
        bytes
    };
    let bad_task = fresh_task(0x81);
    let bad = make(&bad_task, "s".repeat(129));
    plant(&f.rustain.data(), &f.session, &bad_task, &bad);
    let out = f.rustain.out("scope.receipt");
    let output = f.rustain.export(&f.session, &bad_task, &out).await;
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(!out.exists());
    f.assert_refused(
        "scope-signed.receipt",
        &oracle_receipt(&bad, &f.key, DOMAIN),
        &["malformed"],
    );
    let ok_task = fresh_task(0x82);
    plant(
        &f.rustain.data(),
        &f.session,
        &ok_task,
        &make(&ok_task, "s".repeat(128)),
    );
    let output = f
        .rustain
        .export(&f.session, &ok_task, &f.rustain.out("scope-ok.receipt"))
        .await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
}

/// R9: an unexpected entry in the active bucket makes the store lookup fail; the export says so
/// in fixed words and never forwards the entry's name.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_store_lookup_failure_is_not_echoed_by_export() {
    const NAME: &str = "BUCKET-ENTRY-SENTINEL-R9";
    let f = fixture().await;
    let store = record_dir(&f.rustain.data(), &f.session);
    let bucket = store
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    fs::write(bucket.join(NAME), b"x").unwrap();
    let out = f.rustain.out("lookup.receipt");
    let output = f.rustain.export(&f.session, &f.task, &out).await;
    fs::remove_file(bucket.join(NAME)).unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    for stream in [&output.stdout, &output.stderr] {
        assert!(
            !contains(stream, NAME.as_bytes()),
            "the entry name was echoed"
        );
    }
    assert!(!out.exists());
    let ok = f.rustain.export(&f.session, &f.task, &out).await;
    assert_eq!(ok.status.code(), Some(0), "{}", text(&ok));
}

// ===========================================================================================
// AC6 — bounded, private, opt-in
// ===========================================================================================

#[cfg(target_os = "linux")]
#[tokio::test]
async fn max_record_plus_only_one_seal_is_bounded() {
    let f = fixture().await;
    let host = Host::new();
    let data = f.rustain.data();
    // 256 frames + 1 seal (the maximum) and 255 + 1 (the control) both export and verify.
    for (n, models) in [(0x61u8, 254u32), (0x62, 253)] {
        let task = fresh_task(n);
        let source = ended(&task, "m", models);
        assert_eq!(lines(&source).len() as u32, models + 2);
        plant(&data, &f.session, &task, &source);
        let out = f.rustain.out(&format!("max-{models}.receipt"));
        let output = f.rustain.export(&f.session, &task, &out).await;
        assert_eq!(output.status.code(), Some(0), "{models}: {}", text(&output));
        let receipt = fs::read(&out).unwrap();
        assert_eq!(
            lines(&receipt).len() as u32,
            models + 3,
            "exactly one seal more"
        );
        assert!(receipt.len() <= 257 * 4096);
        let got = verify_with(&host, &out, Some(&f.peer));
        assert_eq!(
            (got.code, got.word()),
            (0, "verified"),
            "{models}: {}",
            got.raw
        );
        // The ordinary inspector still reads the stored record.
        let shown = f
            .rustain
            .run(&["session", "work-record", &f.session, "--task", &task])
            .await;
        assert_eq!(shown.status.code(), Some(0), "{}", text(&shown));
        if models == 254 {
            // An extra data frame before the seal makes 257 data frames: refused.
            let mut all = lines(&receipt);
            let seal = all.pop().unwrap();
            let extra = all[1].clone();
            all.push(extra);
            all.push(seal);
            f.assert_refused(
                "257-frames.receipt",
                &join(&all),
                &["too_large", "malformed"],
            );
            // 257 data frames, genuinely signed by the node key: still refused.
            let big = ended(&fresh_task(0x63), "m", 255);
            assert_eq!(lines(&big).len(), 257);
            let signed = oracle_receipt(&big, &f.key, DOMAIN);
            f.assert_refused("257-signed.receipt", &signed, &["too_large", "malformed"]);
            // A huge suffix.
            let mut huge = receipt.clone();
            huge.extend(std::iter::repeat_n(b'x', 3 * 1024 * 1024));
            f.assert_refused("huge-suffix.receipt", &huge, &["too_large"]);
            // A newline-heavy file of the largest size is refused as too large, not collected.
            f.assert_refused("newlines.receipt", &vec![b'\n'; 257 * 4096], &["too_large"]);
            // A frame over 4096 bytes, and a missing final LF.
            let mut fat = lines(&receipt);
            fat[0] = replace_once(&fat[0], "{", &format!("{}{{", " ".repeat(4100)));
            f.assert_refused("fat-frame.receipt", &join(&fat), &["malformed"]);
            let mut no_lf = receipt.clone();
            no_lf.pop();
            f.assert_refused("no-lf.receipt", &no_lf, &["torn"]);
        }
    }
    // A named pipe is refused without blocking on it.
    let fifo = f.rustain.out("pipe.receipt");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    // A killable child with a timeout: a regressed blocking open fails fast, not at shutdown.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_rustain"))
        .env_clear()
        .env("HOME", host.home.path())
        .args(["session", "work-record", "verify"])
        .arg(&fifo)
        .args(["--expect-peer", &f.peer, "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let waited = tokio::time::timeout(Duration::from_secs(20), child.wait()).await;
    let Ok(status) = waited else {
        let _ = child.kill().await;
        panic!("verify blocked on a FIFO");
    };
    assert_eq!(status.unwrap().code(), Some(1));
    // A device and a directory are no input either.
    for special in ["/dev/null", env!("CARGO_TARGET_TMPDIR")] {
        let got = verify_with(&host, Path::new(special), Some(&f.peer));
        assert_eq!(
            (got.code, got.word()),
            (1, "not_a_regular_file"),
            "{special}"
        );
    }
    let absent = verify_with(&host, &f.rustain.out("nothing-here"), Some(&f.peer));
    assert_eq!((absent.code, absent.word()), (1, "unreadable"));
}

fn sse(chunks: &[Value]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn sse_tool_call(id: &str, command: &str) -> String {
    sse(&[
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":id,"type":"function",
             "function":{"name":"Bash","arguments":json!({"command":command}).to_string()}}]},
            "finish_reason":null}]}),
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},
            "finish_reason":"tool_calls"}]}),
        json!({"object":"chat.completion.chunk","choices":[],
            "usage":{"prompt_tokens":5,"completion_tokens":3}}),
    ])
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn receipt_and_diagnostics_do_not_add_secrets() {
    use base64::Engine as _;
    const RESULT: &str = "TOOL-RESULT-SENTINEL-24-4-b2e7";
    const EVIL: &str = "ATTACKER-CONTROLLED-SENTINEL-24-4";
    let rustain = Rustain::new(&[], "").await;
    fs::write(
        rustain.root.path().join("config/config.toml"),
        format!(
            "model = \"wr-model\"\n[provider.wrp]\nprovider_id = \"wrp\"\nkind = \"openai-compatible\"\n\
             model_id = \"wr-model\"\napi_key_env = \"WR_KEY_ENV\"\nsupports_tools = true\n\
             context_window = 32768\ndiscover_models = false\nbase_url = \"{}/v1\"\n",
            rustain.server.uri()
        ),
    )
    .unwrap();
    let finish = sse(&[
        json!({"object":"chat.completion.chunk","choices":[{"index":0,
            "delta":{"content":"all done"},"finish_reason":null}]}),
        json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},
            "finish_reason":"stop"}]}),
        json!({"object":"chat.completion.chunk","choices":[],
            "usage":{"prompt_tokens":5,"completion_tokens":3}}),
    ]);
    for body in [
        sse_tool_call("c1", &format!("echo {}\"{}\"", &RESULT[..8], &RESULT[8..])),
        finish,
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(body),
            )
            .up_to_n_times(1)
            .mount(&rustain.server)
            .await;
    }
    let output = tokio::time::timeout(
        Duration::from_secs(90),
        rustain
            .command(&["ask", "--yolo", &format!("Run the tool {SENTINEL}")])
            .env("WR_KEY_ENV", "CREDENTIAL-SENTINEL-24-4")
            .output(),
    )
    .await
    .expect("rustain did not exit")
    .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    // The tool really produced the sentinel: the provider received it in the next request.
    let requests = rustain.server.received_requests().await.unwrap();
    let posts: Vec<_> = requests
        .iter()
        .filter(|r| r.method.as_str() == "POST")
        .collect();
    assert_eq!(posts.len(), 2, "tool call, then the final answer");
    assert!(
        String::from_utf8_lossy(&posts[1].body).contains(RESULT),
        "the tool's output carried the sentinel to the provider"
    );
    let (key, peer) = rustain.node_key();
    let session = any_session(&rustain.data());
    let source_file = record_files(&rustain.data(), &session).remove(0);
    let task = task_of(&source_file);
    let out = rustain.out("secrets.receipt");
    let exported = rustain.export(&session, &task, &out).await;
    assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));
    let receipt = fs::read(&out).unwrap();
    let host = Host::new();
    let verified = host.run(&[
        "session",
        "work-record",
        "verify",
        out.to_str().unwrap(),
        "--expect-peer",
        &peer,
    ]);
    let verified_json = host.run(&[
        "session",
        "work-record",
        "verify",
        out.to_str().unwrap(),
        "--expect-peer",
        &peer,
        "--json",
    ]);
    let shown = rustain
        .run(&[
            "session",
            "work-record",
            &session,
            "--task",
            &task,
            "--json",
        ])
        .await;
    // Attacker-controlled input: sentinel in an unknown key, a duplicate key, a seal field.
    let all = lines(&receipt);
    let n = all.len() - 1;
    let mut evil_cases: Vec<Vec<u8>> = Vec::new();
    let mut unknown = all.clone();
    unknown[1] = replace_once(&all[1], "{", &format!("{{\"{EVIL}\":1,"));
    evil_cases.push(join(&unknown));
    let mut dup = all.clone();
    dup[1] = replace_once(&all[1], "\"v\":1", &format!("\"v\":1,\"v\":\"{EVIL}\""));
    evil_cases.push(join(&dup));
    let mut sealed = all.clone();
    sealed[n] = replace_once(
        &all[n],
        "\"alg\":\"sha256\"",
        &format!("\"alg\":\"{EVIL}\""),
    );
    evil_cases.push(join(&sealed));
    evil_cases.push(format!("{EVIL}\n").into_bytes());
    evil_cases.push(format!("{{\"kind\":\"{EVIL}\"}}\n").into_bytes());
    let streams = |o: &Output| [o.stdout.clone(), o.stderr.clone()];
    let mut diagnostics: Vec<Vec<u8>> = Vec::new();
    for o in [&output, &exported, &verified, &verified_json, &shown] {
        diagnostics.extend(streams(o));
    }
    for (i, bytes) in evil_cases.iter().enumerate() {
        let file = rustain.out(&format!("evil-{i}.receipt"));
        fs::write(&file, bytes).unwrap();
        for extra in [&[][..], &["--json"][..]] {
            let mut args = vec![
                "session",
                "work-record",
                "verify",
                file.to_str().unwrap(),
                "--expect-peer",
                &peer,
            ];
            args.extend(extra);
            let got = host.run(&args);
            assert_eq!(got.status.code(), Some(1), "{}", text(&got));
            diagnostics.extend(streams(&got));
        }
    }
    // Scan: the receipt, every output stream.
    let der = fs::read(rustain.data().join("peer-identity.pkcs8.der")).unwrap();
    let seed = key.to_bytes();
    let mut secrets: Vec<(String, Vec<u8>)> = Vec::new();
    for (label, bytes) in [("seed", seed.to_vec()), ("pkcs8", der)] {
        secrets.push((format!("{label} raw"), bytes.clone()));
        secrets.push((format!("{label} hex"), hex::encode(&bytes).into_bytes()));
        secrets.push((
            format!("{label} base64"),
            base64::engine::general_purpose::STANDARD
                .encode(&bytes)
                .into_bytes(),
        ));
        secrets.push((
            format!("{label} base64url"),
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(&bytes)
                .into_bytes(),
        ));
    }
    for (label, bytes) in &secrets {
        assert!(!contains(&receipt, bytes), "{label} in the receipt");
        for d in &diagnostics {
            assert!(!contains(d, bytes), "{label} in an output");
        }
    }
    for sentinel in [SENTINEL, RESULT, "CREDENTIAL-SENTINEL-24-4"] {
        assert!(
            !contains(&receipt, sentinel.as_bytes()),
            "{sentinel} in the receipt"
        );
    }
    for d in &diagnostics {
        assert!(!contains(d, EVIL.as_bytes()), "attacker text echoed");
        assert!(!contains(d, SENTINEL.as_bytes()));
        assert!(!contains(d, RESULT.as_bytes()));
        assert!(!contains(d, b"CREDENTIAL-SENTINEL-24-4"));
    }
    // Opt-in: an ordinary turn and a plain read leave no seal and no key behind.
    let stored = fs::read(&source_file).unwrap();
    assert!(!contains(&stored, b"\"kind\":\"seal\""));
    assert!(receipt.starts_with(&stored));
    assert_eq!(
        record_files(&rustain.data(), &session).len(),
        1,
        "no new session data"
    );
}

// ===========================================================================================
// The grammar keeps its legacy selector
// ===========================================================================================

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_session_named_export_is_still_selectable_with_the_escape() {
    let rustain = Rustain::new(&[], "").await;
    // After `--`, `export` and `verify` are session ids, as they always were.
    for name in ["export", "verify"] {
        let listed = rustain.run(&["session", "work-record", "--", name]).await;
        assert_eq!(listed.status.code(), Some(0), "{}", text(&listed));
        assert!(
            text(&listed).contains(&format!("No work record for session {name}")),
            "{}",
            text(&listed)
        );
        // Without it the word is the subcommand, which needs its own arguments.
        let bare = rustain.run(&["session", "work-record", name]).await;
        assert_ne!(bare.status.code(), Some(0), "{}", text(&bare));
    }
    // The unchanged legacy form for an ordinary id.
    let ordinary = rustain.run(&["session", "work-record", "plain-id"]).await;
    assert_eq!(ordinary.status.code(), Some(0), "{}", text(&ordinary));
    assert!(text(&ordinary).contains("none recorded"));
    let json = rustain
        .run(&["session", "work-record", "plain-id", "--json"])
        .await;
    assert_eq!(json.status.code(), Some(0), "{}", text(&json));
}

// ===========================================================================================
// AC1 — settlement (needs the instrumented writer)
// ===========================================================================================

#[cfg(all(feature = "test-instrumentation", target_os = "linux"))]
mod settlement {
    use super::*;

    async fn wait_for(path: &Path) {
        for _ in 0..1500 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("{} never appeared", path.display());
    }

    /// A real `ask` whose terminal sync is held at the gate, from another process.
    fn gated_ask(rustain: &Rustain, gate: &Path) -> tokio::process::Child {
        rustain
            .command(&["ask", &format!("Say the word {SENTINEL}")])
            .env("RUSTAIN_TEST_WORK_RECORD_SYNC_GATE", gate)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[tokio::test]
    async fn no_receipt_while_end_can_be_retracted() {
        // Scenario 1: the sync fails and the end is retracted.
        let rustain = Rustain::new(&["gated"], "").await;
        let (_key, peer) = rustain.node_key();
        let gate = rustain.root.path().join("gate");
        private_dir(&gate);
        let child = gated_ask(&rustain, &gate);
        wait_for(&gate.join("reached")).await;
        let session = any_session(&rustain.data());
        let file = record_files(&rustain.data(), &session).remove(0);
        let task = task_of(&file);
        let visible = wr::read(&fs::read(&file).unwrap()).unwrap();
        assert!(
            matches!(visible.status, wr::Status::Ended(_)),
            "the end is visible"
        );
        let out = rustain.out("paused.receipt");
        let refused = rustain.export(&session, &task, &out).await;
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(
            !out.exists(),
            "no receipt while the end can still be retracted"
        );
        fs::write(gate.join("fail"), b"").unwrap();
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        assert_eq!(done.status.code(), Some(0), "{}", text(&done));
        // Inspection now reads `open`, and export still refuses.
        let after = wr::read(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(after.status, wr::Status::Open, "the end was retracted");
        let shown = rustain
            .run(&[
                "session",
                "work-record",
                &session,
                "--task",
                &task,
                "--json",
            ])
            .await;
        assert!(text(&shown).contains("\"open\""), "{}", text(&shown));
        let again = rustain.export(&session, &task, &out).await;
        assert_eq!(again.status.code(), Some(1), "{}", text(&again));
        assert!(!out.exists());

        // Scenario 2 (positive control): the pause is released to a successful settlement.
        let rustain = Rustain::new(&["gated"], "").await;
        let (_key, peer2) = rustain.node_key();
        let gate = rustain.root.path().join("gate");
        private_dir(&gate);
        let child = gated_ask(&rustain, &gate);
        wait_for(&gate.join("reached")).await;
        let session = any_session(&rustain.data());
        let task = task_of(&record_files(&rustain.data(), &session).remove(0));
        let out = rustain.out("settled.receipt");
        let refused = rustain.export(&session, &task, &out).await;
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(!out.exists());
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        assert_eq!(done.status.code(), Some(0), "{}", text(&done));
        let exported = rustain.export(&session, &task, &out).await;
        assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));
        let got = verify_with(&Host::new(), &out, Some(&peer2));
        assert_eq!((got.code, got.word()), (0, "verified"), "{}", got.raw);
        assert_ne!(peer, peer2, "two hosts, two nodes");
    }
    /// P2: the receipt is published from the descriptor that was written; no staging name ever
    /// exists in the destination, whatever another writer does there.
    #[tokio::test]
    async fn publication_has_no_swappable_staging_name() {
        let f = fixture().await;
        let dest = f.rustain.root.path().join("shared");
        private_dir(&dest);
        let gate = f.rustain.root.path().join("pgate");
        private_dir(&gate);
        let out = dest.join("published.receipt");
        let child = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_PUBLISH_GATE", &gate)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&gate.join("reached")).await;
        // Written and synced, not yet named: the directory holds nothing to swap.
        let names: Vec<_> = fs::read_dir(&dest).unwrap().flatten().collect();
        assert!(names.is_empty(), "a staging name exists: {names:?}");
        // A writer racing in with its own file at a plausible staging name changes nothing.
        fs::write(
            dest.join(".rustain-receipt-0000000000000000.tmp"),
            b"foreign",
        )
        .unwrap();
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        assert_eq!(done.status.code(), Some(0), "{}", text(&done));
        assert_eq!(
            fs::read(&out).unwrap(),
            f.receipt,
            "the bytes that were written"
        );
        assert_eq!(
            fs::read(dest.join(".rustain-receipt-0000000000000000.tmp")).unwrap(),
            b"foreign"
        );
        let got = verify_with(&Host::new(), &out, Some(&f.peer));
        assert_eq!((got.code, got.word()), (0, "verified"));
    }

    /// P6: a destination directory moved into the store after it was authorized is refused at
    /// the second check, before the link.
    #[tokio::test]
    async fn a_destination_moved_into_the_store_during_publication_is_refused() {
        let f = fixture().await;
        let store = record_dir(&f.rustain.data(), &f.session);
        let bucket = store
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        // Same filesystem as the data root, so the directory can be renamed into the store.
        let dest = f.rustain.home.path().join("dest");
        private_dir(&dest);
        let gate = f.rustain.root.path().join("pgate");
        private_dir(&gate);
        let out = dest.join("moved.receipt");
        let child = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_PUBLISH_GATE", &gate)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&gate.join("reached")).await;
        let moved = bucket.join("moved-dest");
        fs::rename(&dest, &moved).unwrap();
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        let leftovers: Vec<_> = fs::read_dir(&moved).unwrap().flatten().collect();
        fs::remove_dir_all(&moved).unwrap();
        assert_eq!(done.status.code(), Some(1), "{}", text(&done));
        assert!(
            leftovers.is_empty(),
            "a receipt reached the store: {leftovers:?}"
        );
    }

    /// P7: a published receipt whose directory could not be synced is reported as published, with
    /// its path, not as "nothing published"; a retry then finds it there.
    #[tokio::test]
    async fn a_failed_directory_sync_reports_the_receipt_as_published() {
        let f = fixture().await;
        let out = f.rustain.out("unsynced.receipt");
        let output = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_PUBLISH_FAIL_DIR_SYNC", "1")
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{}", text(&output));
        let said = text(&output);
        assert!(said.contains("was published as"), "{said}");
        assert!(said.contains(out.to_str().unwrap()), "{said}");
        assert!(!said.contains("nothing was published"), "{said}");
        assert_eq!(fs::read(&out).unwrap(), f.receipt, "the file is complete");
        let retry = f.rustain.export(&f.session, &f.task, &out).await;
        assert_eq!(retry.status.code(), Some(1));
        assert!(text(&retry).contains("already exists"), "{}", text(&retry));
    }

    /// R6: another publisher replaces the final name after the link; the name is never deleted
    /// by the exporter, which reports that it lost control instead.
    #[tokio::test]
    async fn a_name_replaced_after_the_link_is_left_untouched() {
        let f = fixture().await;
        let dest = f.rustain.root.path().join("swap");
        private_dir(&dest);
        let gate = f.rustain.root.path().join("lgate");
        private_dir(&gate);
        let out = dest.join("swapped.receipt");
        let child = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_LINK_GATE", &gate)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&gate.join("reached")).await;
        let foreign = dest.join("foreign");
        fs::write(&foreign, b"someone else's file").unwrap();
        fs::rename(&foreign, &out).unwrap();
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        assert_eq!(done.status.code(), Some(1), "{}", text(&done));
        assert!(
            text(&done).contains("could not be confirmed"),
            "{}",
            text(&done)
        );
        assert_eq!(
            fs::read(&out).unwrap(),
            b"someone else's file",
            "a name that is not provably ours is never deleted"
        );
    }

    /// R8: a destination moved into an already scanned part of the store while the final scan
    /// runs is still caught, because the ancestry walk comes last, right before the link.
    #[tokio::test]
    async fn a_destination_moved_during_the_final_scan_is_refused() {
        let f = fixture().await;
        let store = record_dir(&f.rustain.data(), &f.session);
        let bucket = store
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let dest = f.rustain.home.path().join("dest");
        private_dir(&dest);
        let gate = f.rustain.root.path().join("sgate");
        private_dir(&gate);
        let out = dest.join("scan.receipt");
        let child = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_SCAN_GATE", &gate)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&gate.join("reached")).await;
        let moved = bucket.join("moved-dest");
        fs::rename(&dest, &moved).unwrap();
        fs::write(gate.join("release"), b"").unwrap();
        let done = child.wait_with_output().await.unwrap();
        let leftovers: Vec<_> = fs::read_dir(&moved).unwrap().flatten().collect();
        fs::remove_dir_all(&moved).unwrap();
        assert_eq!(done.status.code(), Some(1), "{}", text(&done));
        assert!(
            leftovers.is_empty(),
            "a receipt reached the store: {leftovers:?}"
        );
    }

    /// R3 / F3(b): a read error during the namespace scan makes the destination's relationship to
    /// the store undetermined, so the export is refused (fail closed). The error is injected
    /// through the test gate, so the witness does not depend on file modes (a privileged runner
    /// bypasses mode 000). The identical destination without the injection exports.
    #[tokio::test]
    async fn a_scan_read_error_fails_the_check_closed() {
        let f = fixture().await;
        // Outside the store and on its device, so the identity scan is what must refuse.
        let dest = f.rustain.home.path().join("dest");
        private_dir(&dest);
        let out = dest.join("x.receipt");
        let refused = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_SCAN_FAIL", "1")
            .output()
            .await
            .unwrap();
        assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
        assert!(
            text(&refused).contains("cannot be determined"),
            "{}",
            text(&refused)
        );
        assert!(!out.exists());
        let ok = f.rustain.export(&f.session, &f.task, &out).await;
        assert_eq!(ok.status.code(), Some(0), "{}", text(&ok));
    }

    /// F2: a gate marker that is a symlink to another file is never written through.
    #[tokio::test]
    async fn a_gate_marker_never_truncates_what_it_resolves_to() {
        let f = fixture().await;
        let dest = f.rustain.root.path().join("marker");
        private_dir(&dest);
        let gate = f.rustain.root.path().join("mgate");
        private_dir(&gate);
        let victim = dest.join("victim");
        fs::write(&victim, b"precious").unwrap();
        symlink(&victim, gate.join("reached")).unwrap();
        let out = dest.join("m.receipt");
        let done = f
            .rustain
            .command(&[
                "session",
                "work-record",
                "export",
                &f.session,
                "--task",
                &f.task,
                "--output",
                out.to_str().unwrap(),
            ])
            .env("RUSTAIN_TEST_LINK_GATE", &gate)
            .output()
            .await
            .unwrap();
        assert_eq!(fs::read(&victim).unwrap(), b"precious");
        assert_ne!(done.status.code(), Some(0), "the collision is surfaced");
        assert!(text(&done).contains("marker collision"), "{}", text(&done));
    }
}

// ===========================================================================================
// The pinned golden vector (ADR-24-4-01 §4): fixed key, fixed record, fixed bytes.
// ===========================================================================================

/// Sanitized: a fixed seed (`0x24` x 32) and a hand-built record. The signature was computed by
/// the oracle above and independently re-derived with OpenSSL (Python `cryptography`) from the
/// seed and the ADR's transcript on 2026-12-18; both agree byte for byte. It is a fixture of
/// this implementation, not a capture from another issuer.
const GOLDEN_PEER: &str = "12205f23ba66a62a6aeffca866a461c0686ae7f869c685e1ea1f69b2b84e84de5bb0";
const GOLDEN_TASK: &str = "24242424242424242424242424242424";
const GOLDEN_RECEIPT: &str = r#"{"agent":{"id":"rustain","parent_task":null,"surface":"ask"},"at_ms":1,"authority":null,"hooks":"not_installed","kind":"begin","mode":"normal","model":{"model":"golden","provider":"golden","tier":"flagship"},"prev":"0000000000000000000000000000000000000000000000000000000000000000","sandbox":{"backend":"noop","enforcing":false,"network":true,"off":true,"policy":"permissive","read_only":[],"roots":[]},"seq":0,"task":"24242424242424242424242424242424","v":1}
{"at_ms":2,"call":0,"kind":"model","model":{"model":"golden","provider":"golden","tier":"flagship"},"prev":"cefffffef875458506128d7f88cbece5ee0393057fe8f872f47abfb23203fc16","seq":1,"task":"24242424242424242424242424242424","v":1}
{"at_ms":3,"authority":null,"complete":false,"gaps":["capped"],"kind":"end","outcome":"failed","prev":"128e6366fcd8bd4dc6100c4ef334f9ce998a4bbbd6ec6326f0a78a697eb16c1c","seq":2,"task":"24242424242424242424242424242424","totals":{"calls":0,"cost_micros":0,"tokens_in":0,"tokens_out":0,"unpriced_calls":0},"v":1}
{"alg":"sha256","at_ms":3,"head":"5aa51c84f6bb2b9b082108e7ca0fc65350de08ac99ac38510fe351a2f0bc80dd","kind":"seal","prev":"5aa51c84f6bb2b9b082108e7ca0fc65350de08ac99ac38510fe351a2f0bc80dd","seq":3,"signature":"ac3667630aa8b115202ddee492a05e8ad462bea889c9fbc61a5bb2e67c0bcdb65aec22d501545c917a6a7f8052540398da04e6e2e0503acaaf50b358ace19d0d","signer":"58936604abda112bc94933569c82f8d0cc0ddf92a3f8329f2f448f7f484a594c","task":"24242424242424242424242424242424","v":1}
"#;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_pinned_golden_vector_is_what_export_writes_and_verify_accepts() {
    use ed25519_dalek::pkcs8::EncodePrivateKey;
    let key = SigningKey::from_bytes(&[0x24; 32]);
    assert_eq!(peer_of(&key.verifying_key()), GOLDEN_PEER);
    let golden = GOLDEN_RECEIPT.as_bytes();
    // The verifier accepts the pinned bytes under the pinned identity, and only that identity.
    let host = Host::new();
    let file = host.home.path().join("golden.receipt");
    fs::write(&file, golden).unwrap();
    let got = verify_with(&host, &file, Some(GOLDEN_PEER));
    assert_eq!((got.code, got.word()), (0, "verified"), "{}", got.raw);
    assert_eq!(got.doc["task"], GOLDEN_TASK);
    assert_eq!(got.doc["outcome"], "failed");
    assert_eq!(got.doc["complete"], false);
    assert_eq!(got.doc["gaps"], json!(["capped"]));
    assert_eq!(
        got.doc["head"],
        "5aa51c84f6bb2b9b082108e7ca0fc65350de08ac99ac38510fe351a2f0bc80dd"
    );
    let other = peer_of(&SigningKey::from_bytes(&[0x25; 32]).verifying_key());
    assert_eq!(
        verify_with(&host, &file, Some(&other)).word(),
        "peer_mismatch"
    );
    // Export with that node key writes exactly those bytes.
    let rustain = Rustain::new(&["one"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let key_file = rustain.data().join("peer-identity.pkcs8.der");
    fs::write(&key_file, key.to_pkcs8_der().unwrap().as_bytes()).unwrap();
    fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600)).unwrap();
    let source = lines(golden)[..3].to_vec();
    plant(&rustain.data(), &session, GOLDEN_TASK, &join(&source));
    let out = rustain.out("golden.receipt");
    let exported = rustain.export(&session, GOLDEN_TASK, &out).await;
    assert_eq!(exported.status.code(), Some(0), "{}", text(&exported));
    assert_eq!(
        fs::read(&out).unwrap(),
        golden,
        "export is byte-for-byte the pinned vector"
    );
    assert!(text(&exported).contains(GOLDEN_PEER));
}

/// Hosts whose export is refused (no `O_TMPFILE`, no `/proc`): the refusal is clear and writes
/// nothing; verification of the same receipts is unaffected (the portable tests above).
#[cfg(not(target_os = "linux"))]
#[tokio::test]
async fn export_is_refused_on_hosts_that_cannot_publish_safely() {
    let rustain = Rustain::new(&["one"], "").await;
    let (output, session) = rustain.ask_new().await;
    assert_eq!(output.status.code(), Some(0), "{}", text(&output));
    let _ = rustain.node_key();
    let task = task_of(&record_files(&rustain.data(), &session).remove(0));
    let out = rustain.out("refused.receipt");
    let refused = rustain.export(&session, &task, &out).await;
    assert_eq!(refused.status.code(), Some(1), "{}", text(&refused));
    assert!(
        text(&refused).contains("only supported on Linux"),
        "{}",
        text(&refused)
    );
    assert!(!out.exists());
}
