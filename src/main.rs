// nekorouter: gateway AI lokal satu binary Rust untuk Termux.
// Terinspirasi 9Router (MIT, decolua). Lihat NOTICE.
mod cli;
mod rtk;
mod translate;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
    Json, Router,
};
use futures_util::StreamExt;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DASHBOARD_GZ: &[u8] = include_bytes!("../static/dashboard.html.gz");
fn gunzip(data: &[u8]) -> String {
    use std::io::Read;
    let mut out = String::new();
    flate2::read::GzDecoder::new(data).read_to_string(&mut out).unwrap_or_default();
    out
}
fn dashboard_html() -> &'static str {
    static CACHE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| gunzip(DASHBOARD_GZ))
}
const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------- Tampilan Termux berwarna ----------
// Warna hanya di TTY dan tanpa NO_COLOR, supaya log file tetap bersih.
fn term_color() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}
fn term_color_stdout() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}
fn stderr_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}
/// Buang karakter kontrol/escape dari teks tak tepercaya sebelum dicetak
/// ke terminal, supaya log tidak bisa menyuntikkan ANSI/hyperlink palsu.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}
fn strip_control(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !is_bidi_control(*c)).collect()
}
fn ansi(code: &str, text: &str, color: bool) -> String {
    if color { format!("\x1b[{}m{}\x1b[0m", code, text) } else { text.to_string() }
}
const C_AMBER: &str = "1;38;5;208";
const C_LABEL: &str = "1;36";
const C_VALUE: &str = "37";
const C_KEY: &str = "1;33";
const C_OK: &str = "1;32";
const C_WARN: &str = "1;33";
const C_ERR: &str = "1;31";
const C_PROVIDER: &str = "36";
const C_MODEL: &str = "35";
const C_DIM: &str = "2";

fn startup_banner(addr: &str, local_key: &str, db_path: &str, color: bool, show_key: bool) -> String {
    let art = [
        "  _  _     _        ___            _",
        " | \\| |___| |_____ | _ \\___ _  _| |_ ___ _ _",
        " | .` / -_) / / _ \\|   / _ \\ || |  _/ -_) '_|",
        " |_|\\_\\___|_\\_\\___/|_|_\\___/\\_,_|\\__\\___|_|",
    ];
    let mut out = String::new();
    for line in art { out.push_str(&ansi(C_AMBER, line, color)); out.push('\n'); }
    // Versi kecil di bawah banner, rata kanan sejajar lebar banner.
    // Tidak ada baris "NekoRouter vX.Y.Z" (desain terkunci Jack).
    let width = art.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let ver = format!("v{}", VERSION);
    let pad = width.saturating_sub(ver.chars().count());
    out.push_str(&format!("{}{}\n", " ".repeat(pad), ansi(C_DIM, &ver, color)));
    let row = |label: &str, value: String, code: &str| {
        format!("{}: {}\n", ansi(C_LABEL, &format!("{:<10}", label), color), ansi(code, &value, color))
    };
    let addr = strip_control(addr);
    out.push_str(&row("Base URL", format!("http://{}/v1", addr), C_VALUE));
    out.push_str(&row("Dashboard", format!("http://{}/dashboard", addr), C_VALUE));
    // API key lokal tampil utuh di terminal atas perintah Jack. Bila stderr
    // bukan TTY (server.log background), samarkan supaya key admin tidak
    // tersimpan permanen di file log. Key provider tidak pernah dicetak.
    // Key/db_path dari env/DB tak tepercaya: strip control/ANSI dulu supaya
    // tidak bisa menyuntikkan escape/hyperlink palsu ke terminal.
    let clean_key = strip_control(local_key);
    let shown_key = if show_key { clean_key } else { mask_key(&clean_key) };
    out.push_str(&row("API key", shown_key, C_KEY));
    out.push_str(&row("Data", strip_control(db_path), C_DIM));
    out.push_str(&format!("{}\n", ansi(C_LABEL, "Log:", color)));
    out
}

/// Warnai satu baris log: tag amber, provider cyan, model magenta,
/// status 2xx hijau, 4xx kuning, 5xx/gagal merah. Tanpa warna bila color=false.
fn colorize_log(line: &str, color: bool) -> String {
    let clean = strip_control(line);
    let line = clean.as_str();
    if !color { return line.to_string(); }
    let mut out = String::new();
    for (i, tok) in line.split(' ').enumerate() {
        if i > 0 { out.push(' '); }
        if tok.starts_with('[') && tok.ends_with(']') {
            out.push_str(&ansi(C_AMBER, tok, true));
        } else if let Some(v) = tok.strip_prefix("provider=") {
            out.push_str(&format!("provider={}", ansi(C_PROVIDER, v, true)));
        } else if let Some(v) = tok.strip_prefix("model=") {
            out.push_str(&format!("model={}", ansi(C_MODEL, v, true)));
        } else if let Some(v) = tok.strip_prefix("status=") {
            let code = match v.parse::<u16>() {
                Ok(s) if (200..300).contains(&s) => C_OK,
                Ok(s) if (400..500).contains(&s) => C_WARN,
                _ => C_ERR,
            };
            out.push_str(&format!("status={}", ansi(code, v, true)));
        } else if tok.ends_with("ms") && tok[..tok.len()-2].chars().all(|c| c.is_ascii_digit()) {
            out.push_str(&ansi(C_DIM, tok, true));
        } else if let Some(v) = tok.strip_prefix("tokens=") {
            out.push_str(&format!("tokens={}", ansi(C_DIM, v, true)));
        } else if tok == "gagal" || tok == "error" || tok == "ditolak" {
            out.push_str(&ansi(C_ERR, tok, true));
        } else {
            out.push_str(tok);
        }
    }
    out
}
fn term_log(line: String) {
    // Label key/model/provider dari user/upstream bisa saja berisi secret
    // yang ditempel tak sengaja: redaksi sebelum cetak (colorize juga
    // strip control).
    eprintln!("{}", colorize_log(&redact_secrets(&line), term_color()));
}

fn def_format() -> String { "openai".into() }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CustomProvider {
    id: i64, name: String, prefix: String, base_url: String,
    #[serde(default)] api_key: String,
    #[serde(default = "def_format")] format: String,
    #[serde(default)] models: Vec<String>,
    #[serde(default)] headers: HashMap<String, String>,
    #[serde(default = "def_true")] enabled: bool,
}
fn def_true() -> bool { true }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Combo { id: i64, name: String, members: Vec<String>, #[serde(default = "def_strategy")] strategy: String }
fn def_strategy() -> String { "fallback".into() }

#[derive(Clone, Serialize, Deserialize)]
// Field lama headroom_*/round_robin di JSON settings tersimpan diabaikan
// serde (unknown field), jadi settings lama tetap ter-parse.
struct Settings {
    #[serde(default = "def_true")] rtk_enabled: bool,
    #[serde(default)] caveman_enabled: bool,
    #[serde(default = "def_true")] ponytail_enabled: bool,
    #[serde(default = "def_true")] pxpipe_enabled: bool,
}
impl Default for Settings { fn default() -> Self { Self { rtk_enabled: true, caveman_enabled: false, ponytail_enabled: true, pxpipe_enabled: true } } }

struct AppState {
    db: Mutex<Connection>,
    client: reqwest::Client,
    started: Instant,
    local_key: String,
    /// Identitas instance untuk /healthz challenge dan supervisor update.
    /// port dari env tervalidasi, data_dir canonical (sama dengan pidfile
    /// cli), start_time field 22 /proc/self/stat (anti PID reuse).
    port: u16,
    data_dir: String,
    start_time: u64,
    rr_counter: Mutex<u64>,
    pool_rr: Mutex<HashMap<String, (i64, i64)>>,
    settings_cache: Mutex<Option<Settings>>,
    custom_cache: Mutex<Option<Vec<CustomProvider>>>,
    combo_cache: Mutex<Option<Vec<Combo>>>,
    gw_inflight: Mutex<HashMap<i64, (i64, f64)>>,
    auth_fail: Mutex<HashMap<String, (i64, i64)>>,
    /// Token bucket challenge /healthz per IP peer (loopback): (token, detik terakhir).
    health_challenge_rate: Mutex<HashMap<String, (f64, i64)>>,
    upstream_sem: Arc<tokio::sync::Semaphore>,
}
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
fn lock_db(st: &AppState) -> std::sync::MutexGuard<'_, Connection> { lock(&st.db) }
/// DATA_DIR canonical: symlink dan path relatif diselesaikan, sama dengan
/// yang ditulis cli ke pidfile. Fallback path mentah bila folder belum ada
/// (test), di server folder dibuat sebelum make_state.
fn canonical_data_dir() -> String {
    let dir = cli::data_dir();
    std::fs::canonicalize(&dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(dir)
}
/// Field 22 /proc/<pid>/stat (starttime). comm di field 2 bisa berisi spasi
/// dan kurung, jadi parse sesudah ") " terakhir: token pertama sesudahnya
/// field 3 (state), field 22 adalah token indeks 19.
fn proc_start_time_from_stat(stat: &str) -> Option<u64> {
    let rest = stat.rsplit(") ").next()?;
    rest.split_whitespace().nth(19)?.parse().ok()
}
fn proc_self_start_time() -> u64 {
    std::fs::read_to_string("/proc/self/stat").ok()
        .and_then(|s| proc_start_time_from_stat(&s)).unwrap_or(0)
}
fn make_state(conn: Connection, client: reqwest::Client, local_key: String) -> Shared {
    Arc::new(AppState {
        db: Mutex::new(conn), client,
        started: Instant::now(), local_key,
        port: cli::port(), data_dir: canonical_data_dir(),
        start_time: proc_self_start_time(),
        rr_counter: Mutex::new(0),
        pool_rr: Mutex::new(HashMap::new()),
        settings_cache: Mutex::new(None), custom_cache: Mutex::new(None),
        combo_cache: Mutex::new(None), gw_inflight: Mutex::new(HashMap::new()),
        auth_fail: Mutex::new(HashMap::new()),
        health_challenge_rate: Mutex::new(HashMap::new()),
        upstream_sem: Arc::new(tokio::sync::Semaphore::new(32)),
    })
}
/// Id custom dari owner "custom:<id>" semua ejaan: case bebas,
/// nol di depan, tanda + dan spasi tepi dibuang. None bila bukan
/// bentuk itu / id tidak positif.
fn custom_owner_id(owner: &str) -> Option<i64> {
    let owner = owner.trim();
    let (head, id) = owner.split_once(':')?;
    if !head.eq_ignore_ascii_case("custom") { return None; }
    let id = id.trim().trim_start_matches('+');
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse::<i64>().ok().filter(|v| *v > 0)
}
/// Owner pool kanonis: "custom:01"/"CUSTOM:1"/"custom:+1" semua
/// "custom:1", supaya satu custom provider tidak pecah jadi
/// beberapa pool. Owner lain hanya di-trim.
fn canonical_pool_owner(owner: &str) -> String {
    match custom_owner_id(owner) {
        Some(id) => format!("custom:{}", id),
        None => owner.trim().to_string(),
    }
}
/// Nama combo unik case-insensitive: "Foo" dan "foo" combo yang
/// sama untuk ekspansi, validasi, dan restriksi.
fn combo_name_eq(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}
fn find_combo<'a>(combos: &'a [Combo], name: &str) -> Option<&'a Combo> {
    combos.iter().find(|c| combo_name_eq(&c.name, name))
}
type Shared = Arc<AppState>;
tokio::task_local! { static GATEWAY_KEY_ID: i64; }
tokio::task_local! { static GATEWAY_RESERVATION: (i64, f64); }
fn current_gateway_reservation() -> (i64, f64) { GATEWAY_RESERVATION.try_with(|v| *v).unwrap_or((0, 0.0)) }
fn current_gateway() -> i64 { GATEWAY_KEY_ID.try_with(|v| *v).unwrap_or(0) }

fn urandom_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut buf = vec![0u8; n];
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut buf)) {
        Ok(()) => buf,
        Err(e) => panic!("tidak bisa membaca /dev/urandom untuk kredensial: {}", e),
    }
}
fn rand_base62(n: usize) -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::with_capacity(n);
    while out.len() < n {
        for b in urandom_bytes(n - out.len() + 8) {
            if b < 248 { out.push(CHARS[(b % 62) as usize] as char); if out.len() == n { break; } }
        }
    }
    out
}
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u8;
    for i in 0..a.len().max(b.len()) {
        diff |= a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}
fn encode_segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}
fn validate_base_url(url: &str) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("base_url tidak valid".into());
    }
    if url.contains('#') { return Err("base_url tidak boleh berisi fragment".into()); }
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://"))
        .ok_or("base_url harus diawali http:// atau https://")?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() { return Err("base_url tanpa host".into()); }
    if authority.contains('@') { return Err("base_url tidak boleh berisi userinfo".into()); }
    let hostport = authority.rsplit(':').next().unwrap_or("");
    let _ = hostport;
    if let Some((host, port)) = authority.rsplit_once(':') {
        if !host.is_empty() && port.parse::<u16>().is_err() { return Err("port base_url tidak valid".into()); }
    }
    Ok(())
}
/// Origin ternormalisasi (skema, host, port efektif) untuk memutuskan
/// kredensial tersimpan boleh dipakai: host/port/skema beda = tujuan
/// beda, kredensial lama tidak boleh ikut terkirim.
fn url_origin(url: &str) -> Option<(String, String, u16)> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" { return None; }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') { return None; }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = tail.strip_prefix(':').and_then(|p| p.parse::<u16>().ok());
        (host.to_ascii_lowercase(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host.to_ascii_lowercase(), port.parse::<u16>().ok())
    } else {
        (authority.to_ascii_lowercase(), None)
    };
    if host.is_empty() { return None; }
    let port = port.unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, host, port))
}
fn same_origin(a: &str, b: &str) -> bool {
    match (url_origin(a), url_origin(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}
fn is_sensitive_header(name: &str) -> bool {
    // Normalisasi pemisah: api_key, api-key, api.key, api+key,
    // api~key, dan apikey sama-sama sensitif; begitu juga
    // x-session-id, private-key, credentials, x-signature,
    // signing-key, csrf, bearer, jwt, passphrase. Segmen dipecah
    // pada semua pemisah non-alfanumerik (termasuk titik/plus/tilde)
    // supaya "author" tidak ikut kena kata "auth", tapi segmen utuh
    // auth/session/private/token/secret kena. Segmen yang BERAKHIRAN
    // key/token/secret/password/auth/credential/session/private/
    // signature juga sensitif (X-CustomKey, mytoken, appsecret,
    // oauth, x.custom.token, x+api+key, x~session), kecuali kata
    // biasa yang kebetulan berakhiran sama (monkey, turkey, dst).
    let n = name.to_ascii_lowercase();
    const SEGMENTS: &[&str] = &[
        "authorization", "auth", "cookie", "token", "secret", "password",
        // "pass" hanya sebagai segmen utuh (x-pass, pass-word):
        // akhiran "pass" tidak dipakai supaya bypass/compass dan
        // kata biasa lain yang berakhiran pass tidak ikut sensitif.
        "pass", "passwd", "passphrase", "passcode", "pwd", "pin", "otp",
        "session", "private",
        "credential", "credentials", "signature", "signing", "csrf",
        "bearer", "jwt", "key",
    ];
    const SUFFIXES: &[&str] = &[
        "key", "token", "secret", "password", "auth", "credential",
        "credentials", "session", "private", "signature",
        // pwd/otp akhiran segmen (mypwd, xotp); pin TIDAK akhiran
        // supaya spin/dolphin tidak ikut sensitif.
        "pwd", "otp", "userpass", "accesscode",
    ];
    const NOT_SENSITIVE: &[&str] = &[
        "monkey", "turkey", "donkey", "hockey", "jockey", "keyboard",
        "obsession",
    ];
    let segment_sensitive = |seg: &str| -> bool {
        // Angka ekor dibuang: token2, key1 tetap sensitif.
        let seg = seg.trim_end_matches(|c: char| c.is_ascii_digit());
        if seg.is_empty() || NOT_SENSITIVE.contains(&seg) { return false; }
        if SEGMENTS.contains(&seg) { return true; }
        SUFFIXES.iter().any(|s| seg.len() > s.len() && seg.ends_with(s))
    };
    if n.split(|c: char| !c.is_ascii_alphanumeric())
        .any(segment_sensitive) { return true; }
    // Bentuk menyatu lintas pemisah yang segmennya sendiri tidak
    // berakhiran kata sensitif: api-key, set-cookie, dst.
    let joined: String = n.chars()
        .filter(|c| c.is_ascii_alphanumeric()).collect();
    ["apikey", "accesskey", "secretkey", "privatekey", "sessionkey",
     "authkey", "clientsecret", "setcookie", "accesscode", "userpass",
     "userpwd", "one-time-password", "onetimepassword"]
        .iter().any(|k| joined.contains(k))
}
/// Lookup header case-insensitive (HTTP header tidak peka huruf):
/// placeholder "Authorization" harus menemukan nilai lama yang
/// tersimpan sebagai "authorization" dan sebaliknya.
fn header_ci<'a>(headers: &'a HashMap<String, String>, name: &str) -> Option<&'a String> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v)
}
fn is_header_placeholder(v: &str) -> bool {
    let t = v.trim();
    t.is_empty() || t == "••••••••"
}
fn redact_headers(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers.iter().map(|(k, v)| (k.clone(),
        if is_sensitive_header(k) { "••••••••".to_string() } else { v.clone() })).collect()
}
/// Redaksi secret dari teks log/error. Cakupan: field berlabel
/// (api_key/access_token/client_secret/password/cookie/... dalam bentuk
/// `label=nilai`, `label: nilai`, JSON `"label": "nilai"`, query URL),
/// skema Authorization (Bearer/Basic/Token), prefix key provider umum
/// (sk-, gsk_, AIza, ghp_, hf_, AKIA, xoxb-, JWT eyJ..., dll), userinfo
/// URL, dan blok private key PEM. Nilai pendek (<4) dan label mirip tapi
/// beda (tokens=239/130) tidak disentuh.
fn redact_secrets(text: &str) -> String {
    fn is_value_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+' | '/' | '=' | '~' | '%')
    }
    // Ganti rentang nilai [at,end) dengan •••• bila cukup panjang.
    fn blank(out: &mut String, at: usize, min_len: usize) -> usize {
        let end = out[at..].find(|c: char| !is_value_char(c))
            .map(|i| at + i).unwrap_or(out.len());
        if end >= at + min_len {
            out.replace_range(at..end, "••••");
            at + "••••".len()
        } else {
            // Maju minimal satu karakter utuh: at bisa menunjuk
            // "•" hasil redaksi sebelumnya (mis. Cookie: session=…)
            // dan at+1 bukan batas karakter.
            let mut nxt = end.max(at + 1);
            while nxt < out.len() && !out.is_char_boundary(nxt) { nxt += 1; }
            nxt
        }
    }
    fn find_ci(hay: &str, needle: &str, from: usize) -> Option<usize> {
        if from >= hay.len() || needle.is_empty() { return None; }
        let hay_l = hay[from..].to_ascii_lowercase();
        hay_l.find(&needle.to_ascii_lowercase()).map(|i| from + i)
    }
    let mut out = text.to_string();
    // Blok PEM private key: buang isi di antara BEGIN/END.
    if let Some(begin) = find_ci(&out, "-----BEGIN", 0) {
        if let Some(key_at) = find_ci(&out, "PRIVATE KEY-----", begin) {
            let body = key_at + "PRIVATE KEY-----".len();
            let end = find_ci(&out, "-----END", body).unwrap_or(out.len());
            out.replace_range(body..end, "••••");
        }
    }
    // Userinfo URL skema://user:password@host -> password dibuang.
    {
        let mut start = 0;
        while let Some(pos) = out[start..].find("://") {
            let auth_at = start + pos + 3;
            let rest = &out[auth_at..];
            let auth_end = rest.find(|c: char| matches!(c, '/' | '?' | '#' | ' ' | '"' | '\''))
                .map(|i| auth_at + i).unwrap_or(out.len());
            if let Some(at_rel) = out[auth_at..auth_end].rfind('@') {
                let at = auth_at + at_rel;
                if let Some(colon_rel) = out[auth_at..at].find(':') {
                    let pw = auth_at + colon_rel + 1;
                    if at > pw {
                        out.replace_range(pw..at, "••••");
                        start = pw + "••••".len();
                        continue;
                    }
                }
            }
            start = auth_end.max(auth_at);
            if start >= out.len() { break; }
        }
    }
    // Skema auth: Bearer/Basic/Token <nilai> (case-insensitive).
    for scheme in ["bearer ", "basic ", "token "] {
        let mut start = 0;
        while let Some(pos) = find_ci(&out, scheme, start) {
            // Hindari kata di tengah kata lain (mis. "retoken ").
            let before_ok = pos == 0
                || !out[..pos].chars().next_back().map(|c| c.is_ascii_alphanumeric() || c == '_').unwrap_or(false);
            if !before_ok { start = pos + scheme.len(); continue; }
            start = blank(&mut out, pos + scheme.len(), 4);
            if start >= out.len() { break; }
        }
    }
    // Field berlabel. Urutkan label panjang dulu supaya x-api-key menang
    // atas api-key/key. Separator: = atau : dengan spasi/kutip opsional
    // (JSON "api_key": "nilai", header x-api-key: nilai, query ?token=).
    const LABELS: &[&str] = &[
        "x-api-key", "x-goog-api-key", "x-api_key", "api_key", "api-key",
        "apikey", "access_token", "refresh_token", "id_token", "auth_token",
        "client_secret", "client-secret", "private_key", "private-key",
        "secret_key", "secret-key", "secret_access_key", "access_key",
        "access-key", "signing_key", "signing-key", "session_token",
        "session_id", "session-id", "session_key", "session-key",
        "access-code", "access_code", "accesscode", "userpass",
        "user-pass", "user_pass", "userpwd", "x-pwd", "x-pin", "x-otp",
        "pwd", "pin", "otp",
        // Bentuk menyatu + segmen key majemuk (x-key, my-key, ...).
        "accesskey", "secretkey", "appsecret", "apisecret",
        "clientsecret", "privatekey", "sessionkey", "authkey",
        "signingkey", "encryptionkey", "masterkey", "consumerkey",
        "appkey", "accesstoken", "refreshtoken", "authtoken",
        "sessiontoken", "bearertoken", "sharedsecret", "secretaccesskey",
        "set-cookie", "cookie", "authorization", "password", "pass-word",
        "passwd", "passphrase", "passcode", "pass", "secret", "token",
        "signature",
        "credentials", "credential", "session", "private", "csrf",
        "bearer", "jwt", "auth", "key",
    ];
    for label in LABELS {
        let mut start = 0;
        while let Some(pos) = find_ci(&out, label, start) {
            let after_label = pos + label.len();
            // Sesudah label harus separator (bukan huruf, jadi
            // tokens=/author= tidak kena). Sebelum label boleh -/_
            // supaya label majemuk (x-session-id:, my_api_key=,
            // aws_secret_access_key=) tetap teredaksi; alnum sebelum
            // label berarti label hanya potongan kata lain.
            let before_ok = pos == 0 || !out[..pos].chars().next_back()
                .map(|c| c.is_ascii_alphanumeric()).unwrap_or(false);
            let mut i = after_label;
            let bytes = out.as_bytes();
            if i < bytes.len() && bytes[i] == b'"' { i += 1; }
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') { i += 1; }
            if !before_ok || i >= bytes.len() || !(bytes[i] == b'=' || bytes[i] == b':') {
                start = after_label;
                continue;
            }
            i += 1;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') { i += 1; }
            // Skema Bearer/Basic sesudah label authorization ditangani
            // di atas; di sini nilai bisa diawali kutip.
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') { i += 1; }
            // cookie/set-cookie: nilai sampai ; atau akhir baris.
            if *label == "cookie" || *label == "set-cookie" {
                let end = out[i..].find(|c: char| matches!(c, ';' | '\n' | '\r' | '"'))
                    .map(|j| i + j).unwrap_or(out.len());
                if end > i + 3 {
                    out.replace_range(i..end, "••••");
                    start = i + "••••".len();
                } else { start = after_label; }
                continue;
            }
            // Label "key" telanjang/majemuk (key=, x-key:, my_key=):
            // nilai pendek adalah nama provider/label di log sendiri,
            // nilai panjang adalah kredensial.
            let min_len = if *label == "key" { 16 } else { 4 };
            start = blank(&mut out, i, min_len);
            if start >= out.len() { break; }
        }
    }
    // Query ?key=<panjang> / &key= hanya bila nilai panjang (label key
    // telanjang di log kita sendiri adalah nama provider pendek).
    for marker in ["?key=", "&key="] {
        let mut start = 0;
        while let Some(pos) = find_ci(&out, marker, start) {
            start = blank(&mut out, pos + marker.len(), 16);
            if start >= out.len() { break; }
        }
    }
    // Label generik apa pun yang sensitif menurut aturan header
    // yang sama (segmen titik/plus/tilde, akhiran key/token/secret/
    // password/auth/credential/session/private/signature):
    // x.api.key: nilai, x+custom+token=nilai, mysecret=nilai,
    // "x~session": "nilai". Label mirip tapi tidak sensitif
    // (tokens=, author=, monkey=) tidak disentuh; label "key"
    // telanjang tetap hanya nilai panjang (nama provider di log).
    {
        let is_label_char = |c: char| c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '+' | '~');
        let mut i = 0usize;
        while i < out.len() {
            let Some(ch) = out[i..].chars().next() else { break };
            if !is_label_char(ch) { i += ch.len_utf8(); continue; }
            let start = i;
            while i < out.len() {
                let c = out[i..].chars().next().unwrap();
                if !is_label_char(c) { break; }
                i += c.len_utf8();
            }
            let label = out[start..i].to_string();
            let mut j = i;
            let bytes = out.as_bytes();
            if j < bytes.len() && bytes[j] == b'"' { j += 1; }
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') { j += 1; }
            if j >= bytes.len() || !(bytes[j] == b'=' || bytes[j] == b':')
                || !is_sensitive_header(&label) {
                continue;
            }
            j += 1;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') { j += 1; }
            if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') { j += 1; }
            let min_len = if label.eq_ignore_ascii_case("key") { 16 } else { 4 };
            i = blank(&mut out, j, min_len).max(i);
        }
    }
    // Prefix key provider umum + JWT. Nilai sesudah prefix dibuang;
    // prefix dipertahankan supaya log tetap bisa didiagnosis.
    const PREFIXES: &[&str] = &[
        "sk-ant-", "sk-proj-", "sk-gw-", "sk-local-", "sk-",
        "gsk_", "xai-", "pplx-", "hf_", "r8_", "AIza",
        "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_",
        "glpat-", "xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-",
        "AKIA", "ASIA", "AIzaSy", "ya29.", "eyJ",
    ];
    for prefix in PREFIXES {
        let mut start = 0;
        while let Some(pos) = out[start..].find(prefix) {
            let at = start + pos + prefix.len();
            // eyJ hanya JWT bila ada dua titik sesudahnya dalam nilai.
            if *prefix == "eyJ" {
                let end = out[at..].find(|c: char| !is_value_char(c))
                    .map(|i| at + i).unwrap_or(out.len());
                if out[at..end].matches('.').count() < 2 {
                    start = at;
                    continue;
                }
            }
            start = blank(&mut out, at, 4);
            if start >= out.len() { break; }
        }
    }
    out
}
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}
fn parse_retry_after(value: Option<&str>, status: u16) -> Option<i64> {
    if !matches!(status, 429 | 503) { return None; }
    let v = value?.trim();
    if let Ok(secs) = v.parse::<i64>() { return Some(secs.clamp(0, 3600)); }
    // HTTP-date IMF-fixdate: Wed, 21 Oct 2015 07:28:00 GMT
    let parts: Vec<&str> = v.split_whitespace().collect();
    if parts.len() >= 5 {
        let day: i64 = parts[1].parse().ok()?;
        let month = match parts[2] { "Jan"=>1,"Feb"=>2,"Mar"=>3,"Apr"=>4,"May"=>5,"Jun"=>6,
            "Jul"=>7,"Aug"=>8,"Sep"=>9,"Oct"=>10,"Nov"=>11,"Dec"=>12, _=>return None };
        let year: i64 = parts[3].parse().ok()?;
        let hms: Vec<i64> = parts[4].split(':').filter_map(|x| x.parse().ok()).collect();
        if hms.len() == 3 {
            let epoch = days_from_civil(year, month, day) * 86400 + hms[0] * 3600 + hms[1] * 60 + hms[2];
            return Some((epoch - now_secs()).clamp(0, 3600));
        }
    }
    None
}

fn now_secs() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

fn gen_key() -> String {
    let mut out = String::from("sk-local-");
    for b in urandom_bytes(32) { out.push_str(&format!("{:02x}", b)); }
    out
}
/// Key lokal minimum 16 byte: key ini juga kunci HMAC proof /healthz,
/// key pendek bisa ditebak offline dari satu pasangan challenge-proof.
/// Tanpa control/CR/LF dan tanpa spasi tepi (header Authorization).
const LOCAL_KEY_MIN_LEN: usize = 16;
fn local_key_valid(key: &str) -> bool {
    key.len() >= LOCAL_KEY_MIN_LEN && key.len() <= 512
        && !key.chars().any(|c| c.is_control() || is_bidi_control(c))
        && !key.starts_with(' ') && !key.ends_with(' ')
}
fn persist_local_key(conn: &Connection, key: &str) -> Result<(), String> {
    kv_set(conn, "local_api_key", key);
    if kv_get(conn, "local_api_key").as_deref() == Some(key) { Ok(()) }
    else { Err("gagal menyimpan key lokal baru ke database".into()) }
}
/// Tentukan key lokal saat serve. Env ROUTER_API_KEY lemah = Err (main
/// exit, tidak diam-diam jatuh ke DB). Key DB lemah/control (warisan
/// versi lama atau DB diubah manual) dirotasi: key baru dibuat, disimpan
/// terverifikasi, key lama tidak dipakai lagi. ROTATE_LOCAL_KEY=1 sama.
fn resolve_local_key(conn: &Connection, env_key: Option<&str>, rotate: bool)
    -> Result<String, String> {
    if let Some(k) = env_key {
        if !local_key_valid(k) {
            return Err(format!(
                "ROUTER_API_KEY terlalu lemah/tidak valid: minimal {} byte, \
                 maksimal 512, tanpa karakter control dan tanpa spasi di tepi. \
                 Key ini kunci proof /healthz, pakai key acak panjang.",
                LOCAL_KEY_MIN_LEN));
        }
        return Ok(k.to_string());
    }
    if rotate {
        let k = gen_key();
        persist_local_key(conn, &k)?;
        return Ok(k);
    }
    match kv_get(conn, "local_api_key") {
        Some(k) if local_key_valid(&k) => Ok(k),
        Some(_) => {
            eprintln!("[key] key lokal di database terlalu pendek/mengandung \
                       control; dirotasi ke key baru (key lama tidak berlaku lagi)");
            let k = gen_key();
            persist_local_key(conn, &k)?;
            Ok(k)
        }
        None => {
            let k = gen_key();
            persist_local_key(conn, &k)?;
            Ok(k)
        }
    }
}


/// Migrasi v0.10.0, idempoten, jalan tiap init_db (termasuk restore backup
/// lama): PIN dihapus, token OAuth lama dinonaktifkan aman lalu tabelnya
/// dibuang. Pool key OAuth TIDAK dihapus: enabled=0 supaya user masih bisa
/// melihat/menghapus manual. Key lama tidak ikut mati kecuali yang
/// terhubung ke token OAuth / berlabel
/// otomatis "OAuth <id>" dari login lama.
/// Ada data lama yang akan dihapus/dinonaktifkan permanen oleh cleanup
/// v0.10.0? Dipakai untuk memutuskan backup pengaman wajib dibuat dulu.
fn v010_cleanup_pending(conn: &Connection) -> bool {
    let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap_or(0);
    if count("SELECT COUNT(*) FROM kv WHERE k='pin_hash'") > 0 { return true; }
    if count("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'") > 0 {
        return true;
    }
    if count("SELECT COUNT(*) FROM provider_keys") > 0 { return true; }
    if count("SELECT COUNT(*) FROM custom_providers WHERE api_key IS NOT NULL AND api_key <> ''") > 0 {
        return true;
    }
    count("SELECT COUNT(*) FROM pool_keys WHERE enabled=1 AND lower(owner) NOT LIKE 'custom:%'") > 0
}
/// Backup pengaman sekali sebelum cleanup destruktif pertama. Bila backup
/// pre-v010-cleanup sudah ada, tidak dibuat lagi tiap start. Bila backup
/// gagal dibuat, kembalikan false: pemanggil menunda cleanup destruktif
/// (tidak ada yang di-drop/dihapus) tapi server tetap jalan, dan cleanup
/// dicoba lagi pada start berikutnya.
fn ensure_pre_v010_cleanup_backup(conn: &Connection, db_path: &str) -> bool {
    if !v010_cleanup_pending(conn) { return true; }
    if db_path.is_empty() || db_path == ":memory:" { return true; }
    let dir = backups_dir_for(db_path);
    let existing = list_backup_entries(&dir).into_iter()
        .any(|(name, size, _)| name.starts_with("pre-v010-cleanup-") && size > 0);
    if existing { return true; }
    match create_backup_locked(conn, db_path, "pre-v010-cleanup") {
        Ok(v) => {
            eprintln!("[db] backup pengaman sebelum cleanup v0.10.0: {}",
                v["name"].as_str().unwrap_or(""));
            true
        }
        Err(e) => {
            eprintln!("[db] backup pengaman cleanup v0.10.0 gagal ({});                        cleanup destruktif ditunda, data lama tidak dihapus", e);
            false
        }
    }
}
fn migrate_v010_cleanup(conn: &Connection) {
    let _ = conn.execute("DELETE FROM kv WHERE k='pin_hash'", []);
    let _ = conn.execute("UPDATE pool_keys SET enabled=0 WHERE lower(owner) NOT LIKE 'custom:%'", []);
    let has_oauth: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'",
        [], |r| r.get(0)).unwrap_or(0);
    if has_oauth > 0 {
        // Terhubung lewat pool_key_id.
        let _ = conn.execute(
            "UPDATE pool_keys SET enabled=0 WHERE id IN              (SELECT pool_key_id FROM oauth_tokens WHERE COALESCE(pool_key_id,0) > 0)", []);
        // Legacy tanpa penghubung: cocokkan nilai tersimpan persis
        // (plaintext lama; ciphertext beda nonce tidak cocok, tapi owner
        // OAuth-only sudah dinonaktifkan di atas).
        let _ = conn.execute(
            "UPDATE pool_keys SET enabled=0 WHERE EXISTS              (SELECT 1 FROM oauth_tokens t WHERE t.provider=pool_keys.owner               AND t.access_token=pool_keys.api_key)", []);
        let _ = conn.execute("DROP TABLE oauth_tokens", []);
    }
}


/// Normalisasi owner pool lama "custom:01"/"CUSTOM:1" ke
/// "custom:1" di semua tabel pool. Baris alias yang bentrok
/// unik dengan baris kanonis (key/settings/quota/health sama)
/// dibuang, baris kanonis menang; sisanya di-update.
fn normalize_pool_owners(conn: &Connection) {
    // pool_keys: UNIQUE(owner, api_key).
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, owner, api_key FROM pool_keys ORDER BY id") {
        let rows: Vec<(i64, String, String)> = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        }).map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        for (id, owner, key) in rows {
            let canon = canonical_pool_owner(&owner);
            if canon == owner { continue; }
            let dup: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND api_key=?2 AND id<>?3",
                params![canon, key, id], |r| r.get(0)).unwrap_or(0);
            if dup > 0 {
                let _ = conn.execute(
                    "DELETE FROM pool_stats WHERE key_id=?1", params![id]);
                let _ = conn.execute(
                    "DELETE FROM quota_cache WHERE key_id=?1", params![id]);
                let _ = conn.execute(
                    "DELETE FROM health_results WHERE key_id=?1", params![id]);
                let _ = conn.execute(
                    "DELETE FROM pool_keys WHERE id=?1", params![id]);
            } else {
                let _ = conn.execute(
                    "UPDATE pool_keys SET owner=?2 WHERE id=?1",
                    params![id, canon]);
            }
        }
    }
    // pool_settings: PK owner.
    if let Ok(mut stmt) = conn.prepare("SELECT owner FROM pool_settings") {
        let owners: Vec<String> = stmt.query_map([], |r| r.get(0))
            .map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        for owner in owners {
            let canon = canonical_pool_owner(&owner);
            if canon == owner { continue; }
            let dup: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pool_settings WHERE owner=?1",
                params![canon], |r| r.get(0)).unwrap_or(0);
            if dup > 0 {
                let _ = conn.execute(
                    "DELETE FROM pool_settings WHERE owner=?1",
                    params![owner]);
            } else {
                let _ = conn.execute(
                    "UPDATE pool_settings SET owner=?2 WHERE owner=?1",
                    params![owner, canon]);
            }
        }
    }
    // quota_cache / health_results: PK (owner, key_id).
    for table in ["quota_cache", "health_results"] {
        let sql = format!("SELECT owner, key_id FROM {}", table);
        if let Ok(mut stmt) = conn.prepare(&sql) {
            let rows: Vec<(String, i64)> = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?))
            }).map(|it| it.filter_map(|r| r.ok()).collect())
                .unwrap_or_default();
            for (owner, key_id) in rows {
                let canon = canonical_pool_owner(&owner);
                if canon == owner { continue; }
                let dup: i64 = conn.query_row(&format!(
                    "SELECT COUNT(*) FROM {} WHERE owner=?1 AND key_id=?2",
                    table), params![canon, key_id], |r| r.get(0))
                    .unwrap_or(0);
                if dup > 0 {
                    let _ = conn.execute(&format!(
                        "DELETE FROM {} WHERE owner=?1 AND key_id=?2",
                        table), params![owner, key_id]);
                } else {
                    let _ = conn.execute(&format!(
                        "UPDATE {} SET owner=?3 WHERE owner=?1 AND key_id=?2",
                        table), params![owner, key_id, canon]);
                }
            }
        }
    }
    // provider_keys legacy: PK (provider_id, api_key).
    if let Ok(mut stmt) = conn.prepare(
        "SELECT provider_id, api_key FROM provider_keys") {
        let rows: Vec<(String, String)> = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?))
        }).map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        for (owner, key) in rows {
            let canon = canonical_pool_owner(&owner);
            if canon == owner { continue; }
            let dup: i64 = conn.query_row(
                "SELECT COUNT(*) FROM provider_keys WHERE provider_id=?1 AND api_key=?2",
                params![canon, key], |r| r.get(0)).unwrap_or(0);
            if dup > 0 {
                let _ = conn.execute(
                    "DELETE FROM provider_keys WHERE provider_id=?1 AND api_key=?2",
                    params![owner, key]);
            } else {
                let _ = conn.execute(
                    "UPDATE provider_keys SET provider_id=?3 WHERE provider_id=?1 AND api_key=?2",
                    params![owner, key, canon]);
            }
        }
    }
}
/// Combo lama yang namanya hanya beda case: yang pertama tetap,
/// berikutnya di-rename "<nama>-2" dst (tidak dihapus) supaya
/// nama unik case-insensitive dan referensi lama tetap ke yang
/// pertama, sama seperti ekspansi ci memilih yang pertama.
fn normalize_combo_names(conn: &Connection) {
    let rows: Vec<(i64, String)> = match conn.prepare(
        "SELECT id, name FROM combos ORDER BY id") {
        Ok(mut stmt) => stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }).map(|it| it.filter_map(|r| r.ok()).collect())
            .unwrap_or_default(),
        Err(_) => return,
    };
    let mut seen: Vec<String> = Vec::new();
    for (id, name) in rows {
        if !seen.iter().any(|n| combo_name_eq(n, &name)) {
            seen.push(name);
            continue;
        }
        let mut suffix = 2;
        loop {
            let base: String = name.chars().take(76).collect();
            let candidate = format!("{}-{}", base, suffix);
            if !seen.iter().any(|n| combo_name_eq(n, &candidate)) {
                if conn.execute(
                    "UPDATE combos SET name=?2 WHERE id=?1",
                    params![id, candidate]).is_ok() {
                    seen.push(candidate);
                }
                break;
            }
            suffix += 1;
        }
    }
}

/// Migrasi v0.12.0: provider bawaan dihapus total. Key lama milik
/// owner bukan custom tidak dihapus diam-diam: tiap owner lama
/// menjadi custom provider NONAKTIF (nama dan prefix dari owner
/// lama, base URL kosong) dan key-nya pindah ke pool custom itu
/// dalam keadaan nonaktif. Jack bisa mengisi base URL lalu
/// mengaktifkan, atau menghapusnya manual di Pool Key. Cookie
/// lama ikut disimpan sebagai key pool nonaktif berlabel
/// "cookie lama". Konfigurasi khusus lama di kv dibuang.
fn migrate_legacy_builtin_owners(conn: &Connection) {
    if kv_get(conn, "legacy_builtin_migrated_v012").is_some() { return; }
    let mut owners: Vec<String> = Vec::new();
    for sql in ["SELECT DISTINCT owner FROM pool_keys",
                "SELECT DISTINCT provider_id FROM cookies",
                "SELECT DISTINCT owner FROM pool_settings"] {
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for o in rows.filter_map(|r| r.ok()) {
                    if custom_owner_id(&o).is_none() && !owners.contains(&o) {
                        owners.push(o);
                    }
                }
            }
        }
    }
    for owner in &owners {
        // Prefix aman dari owner lama.
        let mut prefix: String = owner.trim().to_ascii_lowercase().chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
            .collect();
        prefix = prefix.trim_matches('-').chars().take(40).collect();
        if prefix.is_empty() || prefix == "custom" { prefix = "lama".into(); }
        // Custom yang sudah ada dengan prefix sama dipakai ulang.
        let existing: Option<i64> = conn.query_row(
            "SELECT id FROM custom_providers WHERE lower(prefix)=?1",
            params![prefix], |r| r.get(0)).ok();
        let cid = match existing {
            Some(id) => id,
            None => {
                let mut cand = prefix.clone();
                let mut n = 2;
                loop {
                    match conn.execute(
                        "INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled)
                         VALUES(?1,?2,'','','openai','[]','{}',0)",
                        params![owner.trim(), cand]) {
                        Ok(_) => break conn.last_insert_rowid(),
                        Err(_) => { cand = format!("{}-lama{}", prefix, n); n += 1; if n > 99 { break -1; } }
                    }
                }
            }
        };
        if cid <= 0 { continue; }
        let new_owner = format!("custom:{}", cid);
        // Cookie lama -> key pool nonaktif, tidak hilang. Bila nilai
        // yang sama sudah ada sebagai key custom tujuan, salinan itu
        // yang dipertahankan dan baris cookie lama dibuang.
        if let Ok(cookie) = conn.query_row(
            "SELECT cookie FROM cookies WHERE provider_id=?1",
            params![owner], |r| r.get::<_, String>(0)) {
            if !cookie.trim().is_empty() {
                let dup: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND api_key=?2",
                    params![new_owner, cookie], |r| r.get(0)).unwrap_or(0);
                if dup == 0 {
                    let _ = conn.execute(
                        "INSERT INTO pool_keys(owner,label,api_key,enabled,created_at)
                         VALUES(?1,'cookie lama',?2,0,?3)",
                        params![new_owner, cookie, now_secs()]);
                }
            }
            let _ = conn.execute("DELETE FROM cookies WHERE provider_id=?1", params![owner]);
        }
        // Key lama dipindah satu per satu dan dinonaktifkan: tidak
        // pernah dikirim sebelum Jack mengisi base URL dan
        // mengaktifkan sendiri. Key yang sama persis sudah ada di
        // custom tujuan: salinan lama dibuang, yang di custom
        // dipertahankan, supaya bentrok UNIQUE tidak menggagalkan
        // seluruh pemindahan diam-diam.
        let legacy_keys: Vec<(i64, String)> = {
            let mut rows = Vec::new();
            if let Ok(mut stmt) = conn.prepare(
                "SELECT id,api_key FROM pool_keys WHERE owner=?1") {
                if let Ok(it) = stmt.query_map(params![owner],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                    rows = it.filter_map(|r| r.ok()).collect();
                }
            }
            rows
        };
        for (kid, kval) in legacy_keys {
            let dup: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND api_key=?2",
                params![new_owner, kval], |r| r.get(0)).unwrap_or(0);
            if dup > 0 {
                let _ = conn.execute("DELETE FROM pool_keys WHERE id=?1", params![kid]);
            } else {
                let _ = conn.execute(
                    "UPDATE pool_keys SET owner=?2, enabled=0 WHERE id=?1",
                    params![kid, new_owner]);
            }
        }
        for table in ["quota_cache", "health_results"] {
            let _ = conn.execute(&format!(
                "UPDATE OR IGNORE {} SET owner=?2 WHERE owner=?1", table),
                params![owner, new_owner]);
            let _ = conn.execute(&format!(
                "DELETE FROM {} WHERE owner=?1", table), params![owner]);
        }
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pool_settings WHERE owner=?1",
            params![new_owner], |r| r.get(0)).unwrap_or(0);
        if dup > 0 {
            let _ = conn.execute("DELETE FROM pool_settings WHERE owner=?1", params![owner]);
        } else {
            let _ = conn.execute(
                "UPDATE pool_settings SET owner=?2 WHERE owner=?1",
                params![owner, new_owner]);
        }
        let _ = conn.execute(
            "UPDATE usage SET provider=?2 WHERE provider=?1",
            params![owner, new_owner]);
        let _ = conn.execute(
            "UPDATE pricing SET provider=?2 WHERE lower(provider)=lower(?1)",
            params![owner, new_owner]);
        let _ = conn.execute(
            "UPDATE pricing_tombstones SET provider=?2 WHERE lower(provider)=lower(?1)",
            params![owner, new_owner]);
        eprintln!("[db] key lama {} dimigrasi ke custom nonaktif {} (isi base URL di Add Key untuk memakai lagi)", owner, new_owner);
    }
    let _ = conn.execute("DELETE FROM kv WHERE k LIKE 'provider_config:%'", []);
    let _ = conn.execute("DELETE FROM kv WHERE k LIKE 'openrouter_models%'", []);
    kv_set(conn, "legacy_builtin_migrated_v012", "1");
}
fn init_db(path: &str) -> Connection {
    let conn = Connection::open(path).expect("buka sqlite");
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=5000;");
    let pool_existed: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pool_keys'", [], |r| r.get(0)).unwrap_or(0);
    let pricing_existed: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='pricing'", [], |r| r.get(0)).unwrap_or(0);
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE IF NOT EXISTS provider_keys(provider_id TEXT, api_key TEXT, priority INTEGER DEFAULT 0, cooldown_until INTEGER DEFAULT 0, fail_count INTEGER DEFAULT 0, PRIMARY KEY(provider_id, api_key));
         CREATE TABLE IF NOT EXISTS custom_providers(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, prefix TEXT UNIQUE, base_url TEXT, api_key TEXT, format TEXT, models TEXT, headers TEXT, enabled INTEGER DEFAULT 1);
         CREATE TABLE IF NOT EXISTS combos(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, members TEXT, strategy TEXT);
         CREATE TABLE IF NOT EXISTS usage(id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER, provider TEXT, model TEXT, status INTEGER, latency_ms INTEGER, tokens_in INTEGER DEFAULT 0, tokens_out INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS cookies(provider_id TEXT PRIMARY KEY, cookie TEXT);
         CREATE TABLE IF NOT EXISTS pool_keys(id INTEGER PRIMARY KEY AUTOINCREMENT, owner TEXT NOT NULL, label TEXT NOT NULL, api_key TEXT NOT NULL, enabled INTEGER DEFAULT 1, priority INTEGER DEFAULT 0, rate_limit_rpm INTEGER DEFAULT 0, cooldown_until INTEGER DEFAULT 0, fail_count INTEGER DEFAULT 0, last_error TEXT DEFAULT '', last_used_at INTEGER DEFAULT 0, minute_bucket INTEGER DEFAULT 0, minute_count INTEGER DEFAULT 0, created_at INTEGER DEFAULT 0, UNIQUE(owner, api_key));
         CREATE TABLE IF NOT EXISTS pool_settings(owner TEXT PRIMARY KEY, strategy TEXT DEFAULT 'priority', sticky INTEGER DEFAULT 1);
         CREATE TABLE IF NOT EXISTS pool_stats(key_id INTEGER NOT NULL, day TEXT NOT NULL, requests INTEGER DEFAULT 0, errors INTEGER DEFAULT 0, tokens_in INTEGER DEFAULT 0, tokens_out INTEGER DEFAULT 0, latency_total_ms INTEGER DEFAULT 0, last_used_at INTEGER DEFAULT 0, PRIMARY KEY(key_id, day));
         CREATE TABLE IF NOT EXISTS gateway_keys(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, note TEXT DEFAULT '', api_key TEXT UNIQUE NOT NULL, enabled INTEGER DEFAULT 1, limit_tokens INTEGER DEFAULT 0, limit_usd REAL DEFAULT 0, period TEXT DEFAULT 'monthly', expires_at INTEGER DEFAULT 0, allowed_models TEXT DEFAULT '[]', allowed_providers TEXT DEFAULT '[]', created_at INTEGER DEFAULT 0, last_used_at INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS quota_cache(owner TEXT, key_id INTEGER, label TEXT, available INTEGER DEFAULT 0, source TEXT DEFAULT '', limit_val REAL, used_val REAL, remaining_val REAL, unit TEXT DEFAULT '', reset_at INTEGER DEFAULT 0, checked_at INTEGER DEFAULT 0, note TEXT DEFAULT '', PRIMARY KEY(owner, key_id));
         CREATE TABLE IF NOT EXISTS pricing(provider TEXT NOT NULL, model TEXT NOT NULL, input_usd_per_1m REAL DEFAULT 0, output_usd_per_1m REAL DEFAULT 0, PRIMARY KEY(provider, model));
         CREATE TABLE IF NOT EXISTS pricing_tombstones(provider TEXT NOT NULL, model TEXT NOT NULL, deleted_at INTEGER DEFAULT 0, PRIMARY KEY(provider, model));
         CREATE TABLE IF NOT EXISTS health_results(owner TEXT, key_id INTEGER, label TEXT, ok INTEGER DEFAULT 0, status INTEGER DEFAULT 0, latency_ms INTEGER DEFAULT 0, error TEXT DEFAULT '', checked_at INTEGER DEFAULT 0, PRIMARY KEY(owner, key_id));
         CREATE TABLE IF NOT EXISTS console_logs(id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER, provider TEXT, model TEXT, status INTEGER, latency_ms INTEGER, key_label TEXT DEFAULT '', message TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS dismissed_alerts(id TEXT PRIMARY KEY, fingerprint TEXT, level TEXT, dismissed_at INTEGER);",
    ).expect("init tabel");
    // Migrasi legacy hanya bila pool belum pernah ada. Bila pool sudah ada
    // (upgrade dari versi lama), legacy dibersihkan supaya key yang sudah
    // dihapus dari pool tidak bangkit lagi.
    // Pemulihan marker enkripsi parsial (mode saja, nilai plaintext)
    // sebelum apa pun membaca status terkunci.
    recover_partial_encryption_marker(&conn);
    // Backup pengaman dulu sebelum cleanup destruktif pertama; gagal =
    // cleanup ditunda, bukan data hilang tanpa salinan.
    let cleanup_safe = ensure_pre_v010_cleanup_backup(&conn, path);
    let migrated: i64 = conn.query_row("SELECT COUNT(*) FROM kv WHERE k='pool_migrated_v1'", [], |r| r.get(0)).unwrap_or(0);
    if pool_existed == 0 && migrated == 0 { migrate_pool(&conn); }
    if cleanup_safe {
        let _ = conn.execute("DELETE FROM provider_keys", []);
        let _ = conn.execute("UPDATE custom_providers SET api_key='' WHERE api_key IS NOT NULL AND api_key<>''", []);
    }
    kv_set(&conn, "pool_migrated_v1", "1");
    // Marker mode enkripsi untuk migrasi kelak; 0.7.0 belum mengaktifkan
    // enkripsi kolom, jadi keadaan lama terdeteksi eksplisit sebagai none.
    if kv_get(&conn, "encryption_mode").is_none() {
        kv_set(&conn, "encryption_mode", "none-v1");
    }
    if cleanup_safe { migrate_v010_cleanup(&conn); }
    for col in ["gateway_key_id INTEGER DEFAULT 0", "key_label TEXT DEFAULT ''"] {
        let _ = conn.execute(&format!("ALTER TABLE usage ADD COLUMN {}", col), []);
    }
    let _ = conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_usage_gw_ts ON usage(gateway_key_id, ts);
         CREATE INDEX IF NOT EXISTS idx_usage_ts ON usage(ts);
         CREATE INDEX IF NOT EXISTS idx_console_ts ON console_logs(ts);
         CREATE INDEX IF NOT EXISTS idx_pool_owner ON pool_keys(owner, enabled, priority);");
    normalize_pool_owners(&conn);
    normalize_combo_names(&conn);
    migrate_legacy_builtin_owners(&conn);
    let _ = conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_combos_name_ci ON combos(lower(name))", []);
    // Entri pricing lama ber-prefix dinormalisasi ke
    // provider_id/custom:id sebelum tombstone/seed dinilai.
    migrate_pricing_providers(&conn);
    // Database lama: harga default yang sudah dihapus user sebelum
    // ada tombstone tidak boleh bangkit saat upgrade. Sekali saja,
    // default yang hilang dari tabel pricing lama ditombstone.
    if pricing_existed > 0 && kv_get(&conn, "pricing_tombstone_v1").is_none() {
        for (prov, model, _, _) in DEFAULT_PRICING {
            let exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM pricing WHERE provider=?1 AND model=?2",
                params![prov, model], |r| r.get(0)).unwrap_or(0);
            if exists == 0 {
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO pricing_tombstones(provider,model,deleted_at) VALUES(?1,?2,?3)",
                    params![prov, model, now_secs()]);
            }
        }
    }
    kv_set(&conn, "pricing_tombstone_v1", "1");
    seed_pricing(&conn);
    let _ = conn.execute("DELETE FROM console_logs WHERE ts < ?1", params![now_secs() - 30 * 86400]);
    let _ = conn.execute("DELETE FROM usage WHERE ts < ?1", params![now_secs() - 90 * 86400]);
    // Statistik harian retensi 30 hari.
    let _ = conn.execute("DELETE FROM pool_stats WHERE day < ?1", params![day_string(now_secs() - 30 * 86400)]);
    conn
}

/// Migrasi key lama (provider_keys dan custom_providers.api_key) ke pool
/// tanpa menghilangkan apa pun. Idempoten lewat UNIQUE(owner, api_key).
fn migrate_pool(conn: &Connection) {
    if let Ok(mut stmt) = conn.prepare("SELECT provider_id, api_key, priority, cooldown_until, fail_count FROM provider_keys ORDER BY provider_id, priority, rowid") {
        let rows: Vec<(String,String,i64,i64,i64)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
        for (owner, key, prio, cd, fc) in rows {
            if key.trim().is_empty() { continue; }
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1", params![owner], |r| r.get(0)).unwrap_or(0);
            if let Err(e) = conn.execute("INSERT OR IGNORE INTO pool_keys(owner,label,api_key,priority,cooldown_until,fail_count,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![owner, format!("{} {}", owner, n + 1), key, prio, cd, fc, now_secs()]) { eprintln!("[db] migrasi pool gagal owner={}: {}", owner, e); }
        }
    }
    if let Ok(mut stmt) = conn.prepare("SELECT id, name, api_key FROM custom_providers WHERE api_key IS NOT NULL AND api_key <> '' ORDER BY id") {
        let rows: Vec<(i64,String,String)> = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
        for (id, name, key) in rows {
            let owner = format!("custom:{}", id);
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1", params![owner], |r| r.get(0)).unwrap_or(0);
            if let Err(e) = conn.execute("INSERT OR IGNORE INTO pool_keys(owner,label,api_key,created_at) VALUES(?1,?2,?3,?4)",
                params![owner, format!("{} {}", name, n + 1), key, now_secs()]) {
                eprintln!("[db] migrasi pool custom gagal owner={}: {}", owner, e);
            }
        }
    }
}

/// Tanggal UTC YYYY-MM-DD dari epoch detik (algoritma civil-from-days).
fn day_string(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe/1460 + doe/36524 - doe/146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365*yoe + yoe/4 - yoe/100);
    let mp = (5*doy + 2)/153;
    let d = doy - (153*mp+2)/5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() <= 8 { return "••••••••".to_string(); }
    let head: String = chars[..3].iter().collect();
    let tail: String = chars[chars.len()-2..].iter().collect();
    format!("{}••••••••{}", head, tail)
}

fn kv_get(db: &Connection, k: &str) -> Option<String> {
    db.query_row("SELECT v FROM kv WHERE k=?1", params![k], |r| r.get(0)).ok()
}
fn kv_set(db: &Connection, k: &str, v: &str) {
    let _ = db.execute("INSERT INTO kv(k,v) VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=?2", params![k, v]);
}


// ---------- Migrasi dekripsi database lama ----------
// Password master/enkripsi dihapus di v0.10.0: data baru selalu plaintext.
// Sisa fungsi di bawah hanya untuk dekripsi permanen sekali database lama
// (Argon2id + ChaCha20-Poly1305, nilai "enc:v1:...") lewat
// POST /api/migrate-decrypt atau env MASTER_PASSWORD saat start.
fn b64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = ((c[0] as u32) << 16) | ((*c.get(1).unwrap_or(&0) as u32) << 8) | (*c.get(2).unwrap_or(&0) as u32);
        out.push(T[(n >> 18) as usize & 63] as char); out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    } out
}
fn b64_decode_std(s: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::new();
    for ch in s.chars() { if ch == '=' { break; }
        vals.push(match ch { 'A'..='Z' => ch as u8 - 65, 'a'..='z' => ch as u8 - 71,
            '0'..='9' => ch as u8 + 4, '+' => 62, '/' => 63, _ => return None }); }
    let mut out = Vec::new();
    for c in vals.chunks(4) { if c.len() < 2 { return None; }
        let n = ((c[0] as u32) << 18) | ((c[1] as u32) << 12) | ((*c.get(2).unwrap_or(&0) as u32) << 6) | (*c.get(3).unwrap_or(&0) as u32);
        out.push((n >> 16) as u8); if c.len() > 2 { out.push((n >> 8) as u8); } if c.len() > 3 { out.push(n as u8); } }
    Some(out)
}
fn derive_master(password: &str, salt: &[u8]) -> Result<[u8; 32], String> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(19456, 2, 1, Some(32)).map_err(|e| e.to_string())?;
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; 32];
    argon.hash_password_into(password.as_bytes(), salt, &mut key).map_err(|e| e.to_string())?;
    Ok(key)
}
// Hanya untuk fixture test migrasi; data baru tidak pernah dienkripsi.
#[allow(dead_code)]
fn encrypt_with(key: &[u8; 32], plain: &str) -> String {
    use chacha20poly1305::{aead::{Aead, KeyInit}, ChaCha20Poly1305, Nonce};
    if plain.is_empty() || plain.starts_with("enc:v1:") { return plain.to_string(); }
    let nonce_bytes = urandom_bytes(12);
    let cipher = ChaCha20Poly1305::new(key.into());
    match cipher.encrypt(Nonce::from_slice(&nonce_bytes), plain.as_bytes()) {
        Ok(ct) => format!("enc:v1:{}:{}", b64_encode(&nonce_bytes), b64_encode(&ct)),
        Err(_) => plain.to_string(),
    }
}
fn decrypt_with(key: &[u8; 32], stored: &str) -> Option<String> {
    use chacha20poly1305::{aead::{Aead, KeyInit}, ChaCha20Poly1305, Nonce};
    let rest = stored.strip_prefix("enc:v1:")?;
    let (n, c) = rest.split_once(':')?;
    let nonce = b64_decode_std(n)?; let ct = b64_decode_std(c)?;
    if nonce.len() != 12 { return None; }
    let cipher = ChaCha20Poly1305::new(key.into());
    cipher.decrypt(Nonce::from_slice(&nonce), ct.as_ref()).ok()
        .and_then(|v| String::from_utf8(v).ok())
}
/// Data baru selalu plaintext; nama dipertahankan supaya jalur tulis lama
/// tidak berubah. Tulis kredensial baru ditolak locked_write_guard selama
/// database lama belum didekripsi, jadi plaintext tidak tercampur diam-diam.
fn enc_value(plain: &str) -> String { plain.to_string() }
/// Nilai lama "enc:v1:..." belum bisa dibaca sebelum migrasi dekripsi:
/// kembalikan kosong, jangan pernah bocorkan ciphertext sebagai key.
fn dec_value(stored: &str) -> String {
    if stored.starts_with("enc:v1:") { String::new() } else { stored.to_string() }
}
/// Database lama terenkripsi: mode lama tercatat, atau salt+verifier ada
/// (mode bisa hilang/tertimpa none-v1 pada DB yang lebih tua).
fn migration_needed_db(db: &Connection) -> bool {
    kv_get(db, "encryption_mode").as_deref() == Some("argon2id-chacha20poly1305-v1")
        || (kv_get(db, "encryption_salt").is_some()
            && kv_get(db, "encryption_verifier").is_some())
}
/// Hitung nilai "enc:v1:" yang masih ada di semua kolom kredensial lama.
fn count_encrypted_values(db: &Connection) -> usize {
    let specs = [("pool_keys", "api_key"), ("gateway_keys", "api_key"),
        ("cookies", "cookie"), ("custom_providers", "headers"),
        ("custom_providers", "api_key"), ("provider_keys", "api_key"),
        ("oauth_tokens", "access_token"), ("oauth_tokens", "refresh_token"),
        ("oauth_tokens", "extra")];
    let mut n = 0usize;
    for (table, col) in specs {
        let exists: i64 = db.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table], |r| r.get(0)).unwrap_or(0);
        if exists == 0 { continue; }
        let c: i64 = db.query_row(&format!(
            "SELECT COUNT(*) FROM {} WHERE {} LIKE 'enc:v1:%'", table, col),
            [], |r| r.get(0)).unwrap_or(0);
        n += c.max(0) as usize;
    }
    n
}
/// Migrasi buntu parsial: marker mode tertinggal tanpa salt/verifier
/// (atau salah satunya hilang) padahal semua nilai sudah plaintext.
/// Password tidak akan pernah bisa diverifikasi, jadi database terkunci
/// selamanya tanpa jalan keluar. Bila tidak ada satu pun nilai
/// "enc:v1:", marker basi itu dibersihkan dan database pulih. Bila
/// masih ada nilai terenkripsi, marker TIDAK disentuh: password/backup
/// utuh tetap satu-satunya jalan, tidak ada data yang dikorbankan.
fn recover_partial_encryption_marker(db: &Connection) -> bool {
    let mode = kv_get(db, "encryption_mode");
    let has_salt = kv_get(db, "encryption_salt").is_some();
    let has_verifier = kv_get(db, "encryption_verifier").is_some();
    let partial = (mode.as_deref() == Some("argon2id-chacha20poly1305-v1")
            && !(has_salt && has_verifier))
        || (has_salt != has_verifier);
    if !partial { return false; }
    if count_encrypted_values(db) > 0 { return false; }
    let _ = db.execute(
        "DELETE FROM kv WHERE k IN ('encryption_salt','encryption_verifier','encryption_mode')",
        []);
    eprintln!("[migrasi] marker enkripsi parsial tanpa nilai terenkripsi                dibersihkan, database pulih ke plaintext");
    true
}
fn encryption_locked(st: &Shared) -> bool {
    let db = lock_db(st); migration_needed_db(&db)
}
fn locked_response() -> Response {
    (StatusCode::from_u16(423).unwrap(), Json(json!({"error":{"message":"Database lama masih terenkripsi. Masukkan password lama sekali di dashboard untuk dekripsi permanen, atau set env MASTER_PASSWORD saat start.","type":"auth_error","code":"encryption_locked","encryption_locked":true,"migration_needed":true}}))).into_response()
}
fn locked_write_guard(st: &Shared) -> Option<Response> {
    if encryption_locked(st) { Some(locked_response()) } else { None }
}
fn transform_credentials(db: &Connection, f: &dyn Fn(&str) -> String) -> Result<usize, String> {
    let mut n = 0usize;
    let specs: Vec<(&str, &str, &str)> = vec![
        ("pool_keys", "id", "api_key"), ("gateway_keys", "id", "api_key"),
        ("cookies", "provider_id", "cookie"), ("custom_providers", "id", "headers")];
    for (table, idcol, col) in specs {
        let rows: Vec<(String, String)> = {
            let mut stmt = db.prepare(&format!("SELECT {}, {} FROM {}", idcol, col, table))
                .map_err(|e| e.to_string())?;
            let it = stmt.query_map([], |r| Ok((r.get::<_, rusqlite::types::Value>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default())))
                .map_err(|e| e.to_string())?;
            let mut collected = Vec::new();
            for row in it { collected.push(row.map_err(|e| e.to_string())?); }
            collected.into_iter().map(|(id, v)| (match id {
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Text(t) => t, _ => String::new() }, v)).collect()
        };
        for (id, v) in rows {
            if v.is_empty() { continue; }
            let nv = f(&v);
            if nv != v {
                db.execute(&format!("UPDATE {} SET {}=?1 WHERE {}=?2", table, col, idcol),
                    params![nv, id]).map_err(|e| e.to_string())?;
                n += 1;
            }
        }
    }
    Ok(n)
}
fn count_undecryptable(db: &Connection, key: &[u8; 32]) -> usize {
    let specs = [("pool_keys","api_key"),("gateway_keys","api_key"),("cookies","cookie"),
        ("custom_providers","headers")];
    let mut bad = 0;
    for (table,col) in specs {
        if let Ok(mut stmt) = db.prepare(&format!("SELECT {} FROM {}",col,table)) {
            if let Ok(rows) = stmt.query_map([],|r| r.get::<_,Option<String>>(0)) {
                for v in rows.filter_map(|r| r.ok()).flatten() {
                    if v.starts_with("enc:v1:") && decrypt_with(key,&v).is_none() { bad += 1; }
                }
            }
        }
    }
    bad
}
/// Duplikat UNIQUE sesudah dekripsi: key yang sama tersimpan sekali
/// sebagai plaintext dan sekali sebagai "enc:v1:" (atau dua ciphertext
/// berbeda untuk plaintext sama). UPDATE dekripsi akan menabrak
/// UNIQUE(owner, api_key) / UNIQUE(api_key) dan migrasi gagal berulang
/// dengan error SQLite mentah. Gabungkan di dalam transaksi migrasi:
/// baris pertama dipertahankan (diaktifkan bila duplikatnya aktif),
/// duplikat kredensial yang sama persis dihapus, jumlahnya dilaporkan.
/// Backup pre-migrate-decrypt sudah dibuat sebelum ini, jadi keadaan
/// sebelum penggabungan tetap bisa direstore.
fn dedupe_decrypted_credentials(db: &Connection, key: &[u8; 32])
    -> Result<usize, String> {
    let effective = |v: &str| -> String {
        if v.starts_with("enc:v1:") {
            decrypt_with(key, v).unwrap_or_else(|| v.to_string())
        } else { v.to_string() }
    };
    let mut merged = 0usize;
    // Pool: unik per (owner, api_key).
    let pool_rows: Vec<(i64, String, String, i64)> = {
        let mut stmt = db.prepare(
            "SELECT id,owner,api_key,enabled FROM pool_keys ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(), r.get(3)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };
    let mut seen: std::collections::HashMap<(String, String), i64> =
        std::collections::HashMap::new();
    for (id, owner, value, enabled) in pool_rows {
        let eff = effective(&value);
        if eff.is_empty() { continue; }
        match seen.get(&(owner.clone(), eff.clone())) {
            Some(keep) => {
                if enabled != 0 {
                    db.execute("UPDATE pool_keys SET enabled=1 WHERE id=?1",
                        params![keep]).map_err(|e| e.to_string())?;
                }
                delete_pool_key_db(db, id)?;
                merged += 1;
            }
            None => { seen.insert((owner, eff), id); }
        }
    }
    // Gateway: unik per api_key.
    let gw_rows: Vec<(i64, String, i64)> = {
        let mut stmt = db.prepare(
            "SELECT id,api_key,enabled FROM gateway_keys ORDER BY id")
            .map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?,
            r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get(2)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?
    };
    let mut seen_gw: std::collections::HashMap<String, i64> =
        std::collections::HashMap::new();
    for (id, value, enabled) in gw_rows {
        let eff = effective(&value);
        if eff.is_empty() { continue; }
        match seen_gw.get(&eff) {
            Some(keep) => {
                if enabled != 0 {
                    db.execute("UPDATE gateway_keys SET enabled=1 WHERE id=?1",
                        params![keep]).map_err(|e| e.to_string())?;
                }
                db.execute("DELETE FROM gateway_keys WHERE id=?1",
                    params![id]).map_err(|e| e.to_string())?;
                merged += 1;
            }
            None => { seen_gw.insert(eff, id); }
        }
    }
    Ok(merged)
}
fn pool_key_exists(db: &Connection, owner: &str, plain: &str) -> bool {
    pool_keys_for(db, owner).iter().any(|k| k.api_key == plain)
}

fn load_settings(st: &Shared) -> Settings {
    if let Some(s) = lock(&st.settings_cache).clone() { return s; }
    let db = lock_db(&st);
    let s: Settings = kv_get(&db, "settings").and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
    *lock(&st.settings_cache) = Some(s.clone());
    s
}
/// Bucket rate limit auth terpisah per jalur: "local" (dashboard/API
/// lokal), "gateway" (key gateway /v1), "migrate-decrypt" (password
/// migrasi). Kegagalan satu jalur tidak mengunci jalur lain, dan
/// auth yang berhasil TIDAK mereset hitungan kegagalan: key valid
/// (termasuk gateway pause/kedaluwarsa) tidak bisa dipakai untuk
/// membersihkan bucket lalu menebak lagi. Key benar tetap selalu
/// lolos karena dicek sebelum rate limit; yang dibatasi hanya
/// percobaan key salah, dan jendelanya pulih sendiri <= 60 detik.
fn auth_bucket(kind: &str) -> String {
    match kind {
        "local" => "local:loopback".to_string(),
        "gateway" => "gateway:loopback".to_string(),
        "migrate-decrypt" => "migrate-decrypt".to_string(),
        other => format!("{}:loopback", other),
    }
}
fn auth_rate_ok(st: &Shared, kind: &str) -> bool {
    let bucket = auth_bucket(kind);
    let now = now_secs();
    let mut map = lock(&st.auth_fail);
    if map.len() > 512 { map.retain(|_, (at, _)| now - *at < 120); }
    match map.get(&bucket) { Some((at, n)) if now - at < 60 && *n >= 30 => false, _ => true }
}
fn auth_record(st: &Shared, kind: &str, ok: bool) {
    // Sukses tidak menghapus bucket (lihat komentar auth_bucket).
    if ok { return; }
    let bucket = auth_bucket(kind);
    let now = now_secs();
    let mut map = lock(&st.auth_fail);
    let e = map.entry(bucket).or_insert((now, 0));
    if now - e.0 >= 60 { *e = (now, 0); }
    e.1 += 1;
}
/// Sisa jeda rate limit bucket ini dalam detik (0 = boleh coba lagi).
fn auth_retry_after(st: &Shared, kind: &str) -> i64 {
    let bucket = auth_bucket(kind);
    let now = now_secs();
    let map = lock(&st.auth_fail);
    match map.get(&bucket) {
        Some((at, n)) if *n >= 30 && now - at < 60 => (60 - (now - at)).max(1),
        _ => 0,
    }
}

fn given_key(headers: &HeaderMap) -> Option<String> {
    // Skema Bearer tidak peka huruf dan pemisahnya boleh spasi/tab
    // (satu atau lebih): "BEARER\tkey", "BeArEr  key" sah.
    let bearer = headers.get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            let v = v.trim();
            let (scheme, rest) = v.split_once(|c: char| c == ' ' || c == '\t')?;
            if scheme.eq_ignore_ascii_case("bearer") {
                Some(rest.trim().to_string())
            } else { None }
        });
    bearer
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty())
}
/// Nama header sah RFC 9110 token: alfanumerik + !#$%&'*+-.^_`|~.
/// Nama di luar itu (spasi, titik dua, unicode, kosong) ditolak saat
/// simpan dan dilewati saat kirim, bukan membuat reqwest panik.
fn valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|b|
        b.is_ascii_alphanumeric()
        || matches!(b, b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*'
            | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'))
}
fn valid_header_value(value: &str) -> bool {
    value.chars().all(|c| c == '\t' || !c.is_control())
}
/// None = auth lolos. Key benar tidak ikut terkunci bucket global;
/// key salah sesudah ambang bersama kena 429, bukan 401 lagi.
fn check_auth_response(st: &Shared, headers: &HeaderMap) -> Option<Response> {
    let Some(given) = given_key(headers) else { return Some(unauthorized()) };
    if ct_eq(&given, &st.local_key) { return None; }
    if !auth_rate_ok(st, "local") {
        let retry = auth_retry_after(st, "local").max(1);
        let mut resp = (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":{
            "message":"Terlalu banyak percobaan auth gagal, coba lagi sebentar",
            "type":"auth_error","code":"auth_rate_limited","retry_after_secs":retry}}))).into_response();
        resp.headers_mut().insert(header::RETRY_AFTER, retry.to_string().parse().unwrap());
        return Some(resp);
    }
    auth_record(st, "local", false);
    Some(unauthorized())
}
fn log_console(st: &Shared, provider: &str, model: &str, status: i64, message: &str) {
    let db = lock_db(&st);
    if let Err(e) = db.execute("INSERT INTO console_logs(ts,provider,model,status,latency_ms,key_label,message) VALUES(?1,?2,?3,?4,0,'',?5)",
        params![now_secs(), provider, model, status, redact_secrets(message)]) {
        eprintln!("[db] console log gagal: {}", e);
    }
}
fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"API key lokal salah atau kosong","type":"auth_error"}}))).into_response()
}

#[derive(Clone, Debug)]
struct Target {
    provider_id: String,
    display: String,
    prefix: String,
    base_url: String,
    format: String,
    model: String,
    extra_headers: HashMap<String, String>,
    exact_media_url: bool,
}
/// Fisher-Yates penuh: strategi random combo benar-benar mengacak
/// urutan member, bukan hanya memutar urutan awal.
fn shuffle_members(members: &mut [String], mut seed: u64) {
    if seed == 0 { seed = 0x9e3779b97f4a7c15; }
    for i in (1..members.len()).rev() {
        seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
        let j = (seed % (i as u64 + 1)) as usize;
        members.swap(i, j);
    }
}
fn random_seed() -> u64 {
    let b = urandom_bytes(8);
    u64::from_le_bytes(b.try_into().unwrap_or([0; 8]))
}
/// Ekspansi model/combo menjadi daftar target berurutan untuk fallback.
/// Combo boleh berisi combo sah lain; siklus combo lama ditolak di
/// sini supaya tidak rekursi tanpa akhir.
/// Ekspansi dengan restriksi gateway: target member combo yang
/// terlarang (allowed_models/allowed_providers) dibuang sebelum
/// request jalan, bukan hanya dicek "ada member sah". Nama combo
/// yang eksplisit diizinkan mengizinkan membernya (tetap tunduk
/// allowed_providers). Dipakai chat dan media.
fn expand_targets_restricted(st: &Shared, model: &str,
                             restrictions: Option<&(Vec<String>, Vec<String>)>) -> Vec<Target> {
    expand_targets_restricted_mut(st, model, restrictions, true)
}
/// Ekspansi untuk reservasi harga: himpunan target sama persis
/// eksekusi, tapi tanpa memutar round-robin/mengacak random
/// (efek samping itu hanya milik eksekusi, sekali).
fn expand_targets_restricted_pricing(st: &Shared, model: &str,
                             restrictions: Option<&(Vec<String>, Vec<String>)>) -> Vec<Target> {
    expand_targets_restricted_mut(st, model, restrictions, false)
}
fn expand_targets_restricted_mut(st: &Shared, model: &str,
                             restrictions: Option<&(Vec<String>, Vec<String>)>,
                             mutate: bool) -> Vec<Target> {
    fn inner(st: &Shared, model: &str, seen: &mut Vec<String>,
             restrictions: Option<&(Vec<String>, Vec<String>)>,
             combo_named: bool, mutate: bool) -> Vec<Target> {
        let combos = list_combos(st);
        if let Some(combo) = find_combo(&combos, model) {
            if seen.iter().any(|n| combo_name_eq(n, model)) { return Vec::new(); }
            seen.push(model.to_string());
            let named = combo_named || restrictions
                .map(|(am, _)| model_entry_allowed_st(st, am, model)).unwrap_or(false);
            let mut members = combo.members.clone();
            if mutate && members.len() > 1 && combo.strategy == "round_robin" {
                let mut c = lock(&st.rr_counter); *c += 1;
                let n = members.len(); members.rotate_left((*c as usize) % n);
            } else if mutate && members.len() > 1 && combo.strategy == "random" {
                shuffle_members(&mut members, random_seed());
            }
            let mut out = Vec::new();
            for m in &members { out.extend(inner(st, m, seen, restrictions, named, mutate)); }
            seen.pop();
            return out;
        }
        let targets = expand_single(st, model);
        match restrictions {
            None => targets,
            Some((am, ap)) => targets.into_iter().filter(|t| {
                let leaf = format!("{}/{}", t.prefix, t.model);
                (combo_named || am.is_empty() || model_entry_allowed_st(st, am, &leaf)
                    || model_entry_allowed_st(st, am, model))
                    && (ap.is_empty() || provider_allowed(st, ap, &leaf))
            }).collect(),
        }
    }
    inner(st, model, &mut Vec::new(), restrictions, false, mutate)
}
/// Restriksi gateway aktif untuk request ini (None = key lokal).
fn current_restrictions(st: &Shared) -> Option<(Vec<String>, Vec<String>)> {
    let gw = current_gateway();
    if gw <= 0 { return None; }
    gateway_restrictions(st, gw)
        .filter(|(am, ap)| !am.is_empty() || !ap.is_empty())
}

fn expand_single(st: &Shared, model: &str) -> Vec<Target> {
    let (prefix, rest) = match model.split_once('/') {
        Some((p, r)) => (p.to_string(), r.to_string()),
        None => (String::new(), model.to_string()),
    };
    for cp in list_custom(st) {
        if !cp.enabled { continue; }
        let hit = if prefix.is_empty() { cp.models.iter().any(|m| m == &rest) }
            else { cp.prefix == prefix };
        if hit {
            return vec![Target { provider_id: format!("custom:{}", cp.id), display: cp.name.clone(),
                prefix: cp.prefix.clone(), base_url: cp.base_url.clone(), format: cp.format.clone(),
                model: rest, extra_headers: cp.headers.clone(),
                exact_media_url: false }];
        }
    }
    Vec::new()
}
/// Member combo legacy bisa tersimpan sebagai model telanjang
/// ("gpt-4o" tanpa prefix). Resolusi kanonisnya sama dengan
/// expand_single: custom pertama yang punya model itu,
/// ditulis "prefix/model". Dipakai tampilan katalog dan restriksi
/// gateway supaya combo legacy tampil dan dinilai seperti member
/// prefix/model biasa, bukan hilang/ditolak.
fn canonical_bare_leaf(st: &Shared, model: &str) -> Option<String> {
    if model.contains('/') { return Some(model.to_string()); }
    expand_single(st, model).first()
        .map(|t| format!("{}/{}", t.prefix, t.model))
}
/// Klasifikasi error untuk keputusan fallback/cooldown.
#[derive(Debug, PartialEq)]
enum ErrClass { RetryNext, Cooldown, Fatal }
fn classify(status: u16) -> ErrClass {
    match status {
        401 | 403 => ErrClass::Cooldown,       // key bermasalah, coba akun/provider lain
        408 | 429 => ErrClass::Cooldown,       // rate limit
        500..=599 => ErrClass::RetryNext,
        400 | 404 | 422 => ErrClass::Fatal,    // request/model salah, fallback tidak menolong untuk model sama
        _ => ErrClass::RetryNext,
    }
}
/// Istirahat key per jenis error. Key tidak pernah mati permanen otomatis:
/// sesudah cooldown selesai key sehat lagi, atau dihapus manual.
fn cooldown_secs(status: u16, fail_count: i64) -> i64 {
    let backoff = 1 + fail_count.min(5);
    match status {
        429 => 60 * backoff,          // rate limit, Retry-After menimpa bila ada
        401 | 403 => 3600,            // key bermasalah, istirahat panjang
        402 => 6 * 3600,              // kuota habis, istirahat sampai reset
        408 => 60,
        500..=599 => 30 * backoff,    // server upstream, istirahat pendek
        0 => 15 * backoff.min(4),     // gagal koneksi, istirahat pendek
        _ => 0,                       // 400/404 dll request salah, key tidak dihukum
    }
}

fn list_custom_db(db: &Connection) -> Vec<CustomProvider> {
    let mut stmt = match db.prepare("SELECT id,name,prefix,base_url,api_key,format,models,headers,enabled FROM custom_providers ORDER BY id") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([], |r| {
        Ok(CustomProvider {
            id: r.get(0)?, name: r.get(1)?, prefix: r.get(2)?, base_url: r.get(3)?,
            api_key: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            format: r.get::<_, Option<String>>(5)?.unwrap_or_else(|| "openai".into()),
            models: serde_json::from_str(&r.get::<_, Option<String>>(6)?.unwrap_or_default()).unwrap_or_default(),
            headers: serde_json::from_str(&dec_value(&r.get::<_, Option<String>>(7)?.unwrap_or_default())).unwrap_or_default(),
            enabled: r.get::<_, Option<i64>>(8)?.unwrap_or(1) != 0,
        })
    });
    match rows { Ok(it) => it.filter_map(|r| r.ok()).collect(), Err(_) => Vec::new() }
}

fn list_custom(st: &Shared) -> Vec<CustomProvider> {
    let mut cache = lock(&st.custom_cache);
    if let Some(v) = cache.clone() { return v; }
    let v = { let db = lock_db(&st); list_custom_db(&db) };
    *cache = Some(v.clone());
    v
}
fn invalidate_caches(st: &Shared) {
    *lock(&st.custom_cache) = None;
    *lock(&st.combo_cache) = None;
    *lock(&st.settings_cache) = None;
}
/// Members combo lama bisa tersimpan sebagai array string, object
/// {members:[...]} / {models:[...]}, atau array object {id/model/name}.
/// Semua dibaca jadi members yang benar, bukan kosong diam-diam.
fn parse_combo_members(raw: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return Vec::new() };
    fn from_array(arr: &[Value]) -> Vec<String> {
        arr.iter().filter_map(|item| match item {
            Value::String(t) => Some(t.trim().to_string()),
            Value::Object(o) => ["id", "model", "name"].iter()
                .find_map(|k| o.get(*k).and_then(|x| x.as_str()))
                .map(|t| t.trim().to_string()),
            _ => None,
        }).filter(|t| !t.is_empty()).collect()
    }
    match &v {
        Value::Array(arr) => from_array(arr),
        Value::Object(o) => ["members", "models"].iter()
            .find_map(|k| o.get(*k).and_then(|x| x.as_array()))
            .map(|arr| from_array(arr)).unwrap_or_default(),
        Value::String(t) => vec![t.trim().to_string()].into_iter()
            .filter(|t| !t.is_empty()).collect(),
        _ => Vec::new(),
    }
}
fn list_combos_db(db: &Connection) -> Vec<Combo> {
    let mut stmt = match db.prepare("SELECT id,name,members,strategy FROM combos ORDER BY id") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([], |r| Ok(Combo {
        id: r.get(0)?, name: r.get(1)?,
        members: parse_combo_members(&r.get::<_, Option<String>>(2)?.unwrap_or_default()),
        strategy: r.get::<_, Option<String>>(3)?.unwrap_or_else(|| "fallback".into()),
    }));
    match rows { Ok(it) => it.filter_map(|r| r.ok()).collect(), Err(_) => Vec::new() }
}


fn list_combos(st: &Shared) -> Vec<Combo> {
    let mut cache = lock(&st.combo_cache);
    if let Some(v) = cache.clone() { return v; }
    let v = { let db = lock_db(&st); list_combos_db(&db) };
    *cache = Some(v.clone());
    v
}

#[derive(Clone, Debug)]
struct PoolKey {
    id: i64, owner: String, label: String, api_key: String,
    enabled: bool, priority: i64, rate_limit_rpm: i64,
    cooldown_until: i64, fail_count: i64, last_error: String,
    last_used_at: i64, minute_bucket: i64, minute_count: i64,
    today_requests: i64, today_errors: i64, today_tokens: i64, avg_latency_ms: i64,
    reserved: bool,
}
fn dummy_pool_key(owner: &str, label: &str, api_key: String) -> PoolKey {
    PoolKey { id: 0, owner: owner.to_string(), label: label.to_string(), api_key,
        enabled: true, priority: 0, rate_limit_rpm: 0, cooldown_until: 0, fail_count: 0,
        last_error: String::new(), last_used_at: 0, minute_bucket: 0, minute_count: 0,
        today_requests: 0, today_errors: 0, today_tokens: 0, avg_latency_ms: 0, reserved: false }
}

fn pool_keys_for(db: &Connection, owner: &str) -> Vec<PoolKey> {
    // Owner kanonis di semua pool: "custom:01" membaca pool
    // "custom:1" yang sama, termasuk baris varian lama yang
    // belum termigrasi (owner di hasil selalu kanonis).
    let owner = canonical_pool_owner(owner);
    let today = day_string(now_secs());
    let mut stmt = match db.prepare(
        "SELECT k.id,k.owner,k.label,k.api_key,k.enabled,k.priority,k.rate_limit_rpm,k.cooldown_until,k.fail_count,k.last_error,k.last_used_at,k.minute_bucket,k.minute_count,
                COALESCE(s.requests,0),COALESCE(s.errors,0),COALESCE(s.tokens_in+s.tokens_out,0),
                CASE WHEN COALESCE(s.requests,0)>0 THEN s.latency_total_ms/s.requests ELSE 0 END
         FROM pool_keys k LEFT JOIN pool_stats s ON s.key_id=k.id AND s.day=?2
         WHERE k.owner=?1 OR lower(k.owner) LIKE 'custom:%'
         ORDER BY k.priority, k.id") {
        Ok(s) => s, Err(_) => return Vec::new(),
    };
    stmt.query_map(params![owner, today], |r| Ok(PoolKey {
        id: r.get(0)?, owner: r.get(1)?, label: r.get(2)?, api_key: dec_value(&r.get::<_, String>(3)?),
        enabled: r.get::<_, i64>(4)? != 0, priority: r.get(5)?, rate_limit_rpm: r.get(6)?,
        cooldown_until: r.get(7)?, fail_count: r.get(8)?,
        last_error: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
        last_used_at: r.get(10)?, minute_bucket: r.get(11)?, minute_count: r.get(12)?,
        today_requests: r.get(13)?, today_errors: r.get(14)?, today_tokens: r.get(15)?,
        avg_latency_ms: r.get(16)?, reserved: false,
    })).map(|it| it.filter_map(|r| r.ok())
        .filter(|k| canonical_pool_owner(&k.owner) == owner)
        .map(|mut k| { k.owner = owner.clone(); k })
        .collect()).unwrap_or_default()
}

fn pool_strategy(db: &Connection, owner: &str) -> (String, i64) {
    // Strategi per provider saja; round-robin global dihapus.
    // Owner kanonis, varian lama "custom:01" tetap terbaca.
    let owner = canonical_pool_owner(owner);
    let mut row = db.query_row("SELECT strategy, sticky FROM pool_settings WHERE owner=?1",
        params![owner], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).ok();
    if row.is_none() && custom_owner_id(&owner).is_some() {
        if let Ok(mut stmt) = db.prepare(
            "SELECT owner, strategy, sticky FROM pool_settings WHERE lower(owner) LIKE 'custom:%'") {
            if let Ok(rows) = stmt.query_map([], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?))) {
                row = rows.filter_map(|r| r.ok())
                    .find(|(o, _, _)| canonical_pool_owner(o) == owner)
                    .map(|(_, s, sticky)| (s, sticky));
            }
        }
    }
    match row {
        Some((s, sticky)) => (s, sticky.max(1)),
        None => ("priority".into(), 1),
    }
}

/// Urutkan key sehat sesuai strategi. rr_state = (key_id saat ini, sudah dipakai berapa kali).
fn order_pool_keys(mut keys: Vec<PoolKey>, strategy: &str, sticky: i64,
                   rr_state: &mut (i64, i64), rand_seed: u64) -> Vec<PoolKey> {
    match strategy {
        "round_robin" => {
            if keys.len() > 1 {
                let pos = keys.iter().position(|k| k.id == rr_state.0).unwrap_or(0);
                keys.rotate_left(pos);
                rr_state.1 += 1;
                if rr_state.1 >= sticky.max(1) {
                    rr_state.0 = keys[1].id;
                    rr_state.1 = 0;
                } else {
                    rr_state.0 = keys[0].id;
                }
            }
            keys
        }
        "quota" => { keys.sort_by_key(|k| (k.today_tokens, k.today_requests, k.priority, k.id)); keys }
        "latency" => { keys.sort_by_key(|k| (if k.avg_latency_ms == 0 { i64::MIN } else { k.avg_latency_ms }, k.id)); keys }
        "weighted_random" => {
            // Bobot dari prioritas dan riwayat gagal; acak berbobot deterministik dari seed.
            let mut x = rand_seed ^ 0x9e3779b97f4a7c15;
            let mut scored: Vec<(u64, PoolKey)> = keys.into_iter().map(|k| {
                x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                let weight = (100i64 - k.priority.clamp(-20, 90) * 5).clamp(5, 200) as u64 / (1 + k.fail_count.max(0) as u64);
                ((x % 1000) * weight.max(1), k)
            }).collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0));
            scored.into_iter().map(|(_, k)| k).collect()
        }
        _ => keys, // priority: sudah urut priority, id dari SQL
    }
}

struct PickResult { keys: Vec<PoolKey>, total: usize, enabled_total: usize, wake_at: Option<i64> }

/// Satu-satunya jalan mengambil key untuk semua jalur penerusan
/// custom: chat, media/search, combo.
fn pick_pool(st: &Shared, target: &Target) -> PickResult {
    let now = now_secs();
    let minute = now / 60;
    // Satu lock DB untuk baca pool, strategi, kuota habis, urutan, dan
    // reservasi RPM key pertama: atomik terhadap pick konkuren.
    let db = lock_db(&st);
    let all = pool_keys_for(&db, &target.provider_id);
    let (strategy, sticky) = pool_strategy(&db, &target.provider_id);
    let total = all.len();
    if total == 0 && target.provider_id.starts_with("custom:") {
        return PickResult { keys: vec![dummy_pool_key(&target.provider_id, "tanpa key", String::new())],
            total: 0, enabled_total: 0, wake_at: None };
    }
    let wake_at = all.iter().filter(|k| k.enabled && k.cooldown_until > now)
        .map(|k| k.cooldown_until).min();
    let mut quota_exhausted: std::collections::HashSet<i64> = Default::default();
    if let Ok(mut stmt) = db.prepare("SELECT key_id FROM quota_cache WHERE owner=?1 AND available=1 AND remaining_val IS NOT NULL AND remaining_val<=0 AND checked_at>?2") {
        if let Ok(rows) = stmt.query_map(params![target.provider_id, now - 86400], |r| r.get::<_, i64>(0)) {
            for id in rows.filter_map(|r| r.ok()) { quota_exhausted.insert(id); }
        }
    }
    let all_enabled = all.iter().filter(|k| k.enabled).count();
    let healthy: Vec<PoolKey> = all.into_iter().filter(|k| {
        k.enabled && k.cooldown_until <= now && !quota_exhausted.contains(&k.id)
            && !(k.rate_limit_rpm > 0 && k.minute_bucket == minute && k.minute_count >= k.rate_limit_rpm)
    }).collect();
    let seed = { let mut c = lock(&st.rr_counter); *c = c.wrapping_add(1); *c };
    let mut keys = {
        let mut rr_map = lock(&st.pool_rr);
        let state = rr_map.entry(target.provider_id.clone()).or_insert((0, 0));
        order_pool_keys(healthy, &strategy, sticky, state, seed.wrapping_mul(0x2545f4914f6cdd1d) ^ now as u64)
    };
    // Reservasi RPM key pertama sekarang juga.
    if let Some(first) = keys.first_mut() {
        if first.id > 0 {
            let changed = db.execute(
                "UPDATE pool_keys SET minute_count=CASE WHEN minute_bucket=?2 THEN minute_count+1 ELSE 1 END, minute_bucket=?2
                 WHERE id=?1 AND (rate_limit_rpm<=0 OR minute_bucket<>?2 OR minute_count<rate_limit_rpm)",
                params![first.id, minute]).unwrap_or(0);
            if changed > 0 { first.reserved = true; }
            else { keys.remove(0); }
        }
    }
    let enabled_total = all_enabled;
    PickResult { keys, total, enabled_total, wake_at }
}
/// Reservasi RPM key fallback tepat sebelum dipakai. True bila boleh jalan.
fn reserve_pool_key(st: &Shared, key: &PoolKey) -> bool {
    if key.id <= 0 || key.reserved { return true; }
    let minute = now_secs() / 60;
    let db = lock_db(&st);
    db.execute(
        "UPDATE pool_keys SET minute_count=CASE WHEN minute_bucket=?2 THEN minute_count+1 ELSE 1 END, minute_bucket=?2
         WHERE id=?1 AND enabled=1 AND cooldown_until<=?3 AND (rate_limit_rpm<=0 OR minute_bucket<>?2 OR minute_count<rate_limit_rpm)",
        params![key.id, minute, now_secs()]).unwrap_or(0) > 0
}

/// Pesan pool kosong yang jujur: semua nonaktif bukan "bangun dalam
/// 0 detik", cooldown menyebut waktu bangun, kuota/RPM habis disebut
/// apa adanya. Return (status, body, pesan log).
fn pool_empty_error(target: &Target, pick: &PickResult) -> (u16, Value, &'static str) {
    if pick.total == 0 {
        return (401, json!({"error":{"message":format!("Provider {} belum ada API key. Isi lewat tab Pool Key di dashboard.", target.display),
            "type":"auth_error","code":"missing_api_key","provider":target.provider_id}}),
            "pool kosong, belum ada API key");
    }
    if pick.enabled_total == 0 {
        return (401, json!({"error":{"message":format!("Semua API key pool {} nonaktif. Aktifkan salah satu di tab Pool Key.", target.display),
            "type":"auth_error","code":"pool_disabled","provider":target.provider_id}}),
            "semua key pool nonaktif");
    }
    if let Some(wake) = pick.wake_at {
        return (429, json!({"error":{"message":format!("Semua API key pool {} sedang istirahat (cooldown). Key pertama bangun dalam {} detik, atau bangunkan manual di tab Pool Key.", target.display, (wake - now_secs()).max(1)),
            "type":"rate_limit_error","code":"pool_cooldown","provider":target.provider_id,"wake_at":wake}}),
            "semua key pool cooldown");
    }
    (429, json!({"error":{"message":format!("Semua API key pool {} sedang tidak tersedia (kuota atau batas per menit habis). Coba lagi sebentar.", target.display),
        "type":"rate_limit_error","code":"pool_unavailable","provider":target.provider_id}}),
        "semua key pool kuota/RPM habis")
}
/// Estimasi token kasar untuk usage yang tidak dilaporkan upstream
/// (streaming tanpa usage): limit gateway tetap terhitung.
fn floor_usage_to_reservation(tin: i64, tout: i64, floor_total: i64) -> (i64, i64) {
    let total = tin.saturating_add(tout);
    if floor_total > total { (tin, tout.saturating_add(floor_total - total)) } else { (tin, tout) }
}
fn estimate_text_tokens(text: &str) -> i64 {
    ((text.chars().count() as i64) / 4).max(1)
}
/// Estimasi output dari SEMUA choices (n>1): konten teks/array,
/// reasoning, dan tool call tiap choice ikut dihitung, bukan
/// choice pertama saja.
fn estimate_completion_tokens(completion: &Value) -> i64 {
    let mut chars = 0i64;
    if let Some(choices) = completion.get("choices").and_then(|c| c.as_array()) {
        for choice in choices {
            let msg = choice.get("message").unwrap_or(&Value::Null);
            match msg.get("content") {
                Some(Value::String(s)) => chars += s.chars().count() as i64,
                Some(Value::Array(parts)) => {
                    for part in parts {
                        if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                            chars += t.chars().count() as i64;
                        }
                    }
                }
                _ => {}
            }
            if let Some(t) = msg.get("reasoning_content")
                .and_then(|t| t.as_str()) {
                chars += t.chars().count() as i64;
            }
            if let Some(calls) = msg.get("tool_calls").and_then(|c| c.as_array()) {
                for call in calls {
                    if let Some(n) = call.pointer("/function/name")
                        .and_then(|t| t.as_str()) {
                        chars += n.chars().count() as i64;
                    }
                    if let Some(a) = call.pointer("/function/arguments")
                        .and_then(|t| t.as_str()) {
                        chars += a.chars().count() as i64;
                    }
                }
            }
            if let Some(t) = choice.get("text").and_then(|t| t.as_str()) {
                chars += t.chars().count() as i64;
            }
        }
    }
    (chars / 4).max(1)
}
/// Komponen usage yang benar-benar dilaporkan upstream:
/// (prompt, completion, total), masing-masing Option. Nilai
/// negatif/bukan angka dianggap tidak dilaporkan. Semua format:
/// OpenAI, Anthropic, Bedrock, Gemini, Ollama, Responses.
fn reported_usage_components(parsed: &Value)
    -> (Option<i64>, Option<i64>, Option<i64>) {
    fn component(v: &Value, pointers: &[&str]) -> Option<i64> {
        pointers.iter().find_map(|pointer| {
            let x = v.pointer(pointer)?;
            if let Some(n) = x.as_i64() {
                return if n >= 0 { Some(n) } else { None };
            }
            if let Some(n) = x.as_u64() {
                return i64::try_from(n).ok();
            }
            let f = x.as_f64()?;
            if f.is_finite() && f >= 0.0 && f.fract() == 0.0
                && f <= i64::MAX as f64 {
                Some(f as i64)
            } else { None }
        })
    }
    (
        component(parsed, &["/usage/prompt_tokens", "/usage/input_tokens",
            "/usage/inputTokens", "/usageMetadata/promptTokenCount",
            "/prompt_eval_count"]),
        component(parsed, &["/usage/completion_tokens",
            "/usage/output_tokens", "/usage/outputTokens",
            "/usageMetadata/candidatesTokenCount", "/eval_count"]),
        component(parsed, &["/usage/total_tokens", "/usage/totalTokens",
            "/usageMetadata/totalTokenCount"]),
    )
}
/// Upstream benar-benar melaporkan usage (komponen apa pun)?
/// Dicek dari body mentah sebelum konversi (konversi mengisi
/// usage 0 bila tidak ada).
#[cfg(test)]
fn upstream_usage_reported(parsed: &Value) -> bool {
    let (tin, tout, total) = reported_usage_components(parsed);
    tin.is_some() || tout.is_some() || total.is_some()
}
/// Rekonsiliasi usage tercatat. Kedua komponen dilaporkan =
/// dipercaya apa adanya (total yang lebih besar dari jumlahnya
/// ditambahkan ke output). Usage PARSIAL (hanya total, hanya
/// prompt, atau hanya completion) dan tanpa usage: tiap komponen
/// di-floor ke estimasinya sendiri, lalu total di-floor ke
/// reservasi/estimasi penuh dan ke total yang dilaporkan.
/// Tanpa ini usage total/prompt saja yang kecil tercatat apa
/// adanya dan hardcap bisa dilewati.
fn reconcile_usage(reported: (Option<i64>, Option<i64>, Option<i64>),
                   est_in: i64, est_out: i64, floor_total: i64)
    -> (i64, i64) {
    let (tin, tout, total) = reported;
    if let (Some(a), Some(b)) = (tin, tout) {
        let mut tout = b;
        if let Some(t) = total {
            if t > a.saturating_add(b) { tout = t - a; }
        }
        return (a, tout);
    }
    let tin = tin.unwrap_or(0).max(est_in.max(0));
    let mut tout = tout.unwrap_or(0).max(est_out.max(0));
    let floor = floor_total.max(total.unwrap_or(0));
    if floor > tin.saturating_add(tout) {
        tout = tout.saturating_add(floor - tin.saturating_add(tout));
    }
    (tin, tout)
}
fn estimate_prompt_tokens(body: &Value) -> i64 {
    let text = flatten_prompt(body);
    if text.is_empty() {
        (body.to_string().len() as i64 / 4).max(1)
    } else { estimate_text_tokens(&text) }
}
fn record_result(st: &Shared, target: &Target, key: &PoolKey, status: u16,
                 latency_ms: i64, tin: i64, tout: i64, retry_after: Option<i64>) {
    record_result_gw(st, target, key, status, latency_ms, tin, tout, retry_after, current_gateway())
}
fn record_result_gw(st: &Shared, target: &Target, key: &PoolKey, status: u16,
                 latency_ms: i64, tin: i64, tout: i64, retry_after: Option<i64>, gateway_key_id: i64) {
    let db = lock_db(&st);
    let now = now_secs();
    let tin = tin.max(0); let tout = tout.max(0);
    // Satu transaksi untuk usage, log, stats, dan status key.
    if let Err(e) = db.execute_batch("BEGIN IMMEDIATE") {
        eprintln!("[db] record_result BEGIN gagal: {}", e); return;
    }
    let run = |sql: &str, params: &[&dyn rusqlite::ToSql]| {
        if let Err(e) = db.execute(sql, params) { eprintln!("[db] record_result gagal: {}", e); }
    };
    run("INSERT INTO usage(ts,provider,model,status,latency_ms,tokens_in,tokens_out,gateway_key_id,key_label) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![now, target.provider_id, target.model, status as i64, latency_ms, tin, tout, gateway_key_id, key.label]);
    let msg = if (200..300).contains(&(status as i64)) { "ok".to_string() }
        else if status == 0 { "gagal koneksi upstream".to_string() } else { format!("upstream HTTP {}", status) };
    run("INSERT INTO console_logs(ts,provider,model,status,latency_ms,key_label,message) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![now, target.provider_id, target.model, status as i64, latency_ms, key.label, msg]);
    if gateway_key_id > 0 {
        run("UPDATE gateway_keys SET last_used_at=?2 WHERE id=?1", params![gateway_key_id, now]);
    }
    if key.id > 0 {
        let is_err = !(200..300).contains(&(status as i64));
        run("INSERT INTO pool_stats(key_id,day,requests,errors,tokens_in,tokens_out,latency_total_ms,last_used_at)
             VALUES(?1,?2,1,?3,?4,?5,?6,?7)
             ON CONFLICT(key_id,day) DO UPDATE SET requests=requests+1, errors=errors+?3,
               tokens_in=tokens_in+?4, tokens_out=tokens_out+?5,
               latency_total_ms=latency_total_ms+?6, last_used_at=?7",
            params![key.id, day_string(now), is_err as i64, tin, tout, latency_ms, now]);
        if key.reserved {
            run("UPDATE pool_keys SET last_used_at=?2 WHERE id=?1", params![key.id, now]);
        } else {
            let minute = now / 60;
            run("UPDATE pool_keys SET last_used_at=?2,
                   minute_count=CASE WHEN minute_bucket=?3 THEN minute_count+1 ELSE 1 END,
                   minute_bucket=?3 WHERE id=?1", params![key.id, now, minute]);
        }
        if !is_err {
            // Compare-and-swap: jangan hapus cooldown yang dipasang request
            // konkuren yang gagal sesudah key ini diambil.
            run("UPDATE pool_keys SET fail_count=0, cooldown_until=0, last_error='' WHERE id=?1 AND cooldown_until=?2",
                params![key.id, key.cooldown_until]);
        } else {
            let cd = retry_after.filter(|r| *r > 0).map(|r| r.min(3600))
                .unwrap_or_else(|| cooldown_secs(status, key.fail_count));
            let label = if status == 0 { "gagal koneksi upstream".to_string() }
                else { format!("HTTP {}", status) };
            if cd > 0 {
                run("UPDATE pool_keys SET fail_count=fail_count+1, cooldown_until=MAX(cooldown_until,?2), last_error=?3 WHERE id=?1",
                    params![key.id, now + cd, label]);
            } else {
                run("UPDATE pool_keys SET last_error=?2 WHERE id=?1",
                    params![key.id, label]);
            }
        }
    }
    if let Err(e) = db.execute_batch("COMMIT") {
        eprintln!("[db] record_result COMMIT gagal: {}", e);
        let _ = db.execute_batch("ROLLBACK");
    }
}
/// Baca body upstream dengan batas keras.
async fn read_body_limited(resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if out.len() + chunk.len() > limit { return Err(format!("body upstream melebihi {} byte", limit)); }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Bangun request upstream sesuai format provider. Return (url, body).
fn upstream_request(target: &Target, body: &Value) -> (String, Value) {
    // Semua format chat menerima batas kanonis (default 4096 bila
    // klien tidak memberi batas), alias lama tidak diteruskan.
    let mut normalized = body.clone();
    normalize_output_limit(&mut normalized);
    let body = &normalized;
    match target.format.as_str() {
        "anthropic" => {
            let base = target.base_url.trim_end_matches('/');
            let url = if base.ends_with("/messages") { base.to_string() }
                else if base.ends_with("/v1") { format!("{}/messages", base) }
                else { format!("{}/v1/messages", base) };
            (url, translate::openai_to_anthropic(body, &target.model))
        }
        "gemini" => {
            let base = target.base_url.trim_end_matches('/');
            let url = if base.ends_with("/models") {
                format!("{}/{}:generateContent", base, encode_segment(&target.model))
            } else if base.ends_with("/v1beta") || base.ends_with("/v1") {
                format!("{}/models/{}:generateContent", base, encode_segment(&target.model))
            } else if base.contains("generativelanguage") {
                format!("{}/v1beta/models/{}:generateContent", base, encode_segment(&target.model))
            } else { format!("{}/models/{}:generateContent", base, encode_segment(&target.model)) };
            (url, translate::openai_to_gemini(body))
        }
        "ollama" => {
            let base = target.base_url.trim_end_matches('/');
            let url = if base.ends_with("/api/chat") || base.ends_with("/chat/completions") {
                base.to_string()
            } else if base.ends_with("/v1") { format!("{}/chat/completions", base) }
            else { format!("{}/api/chat", base) };
            if url.ends_with("/chat/completions") {
                let mut b = body.clone(); b["model"] = json!(target.model); (url, b)
            } else { (url, translate::openai_to_ollama(body, &target.model)) }
        }
        _ => {
            let base = target.base_url.trim_end_matches('/');
            let url = if base.ends_with("/chat/completions") || base.ends_with("/chat") || base.ends_with("/responses") {
                base.to_string()
            } else if base.ends_with("/v1") || base.contains("/v1/") {
                format!("{}/chat/completions", base)
            } else { format!("{}/v1/chat/completions", base) };
            if url.ends_with("/responses") {
                // Upstream Responses API: terjemahkan chat -> responses.
                let mut rb = json!({"model": target.model, "stream": false,
                    "input": body.get("messages").cloned().unwrap_or(json!([]))});
                if let Some(t) = body.get("tools") { rb["tools"] = t.clone(); }
                rb["max_output_tokens"] = json!(
                    translate::client_output_limit(body).unwrap_or(4096));
                if let Some(v) = body.get("temperature") { rb["temperature"] = v.clone(); }
                (url, rb)
            } else {
                let mut b = body.clone(); b["model"] = json!(target.model); (url, b)
            }
        }
    }
}

fn convert_response(target: &Target, resp: &Value) -> Value {
    if resp.get("object").and_then(|o| o.as_str()) == Some("response") {
        // Upstream Responses API -> chat completion.
        let text = resp.get("output_text").and_then(|t| t.as_str()).map(|s| s.to_string())
            .unwrap_or_else(|| resp.get("output").and_then(|o| o.as_array())
                .map(|items| items.iter().filter_map(|i| i.get("content").and_then(|c| c.as_array()))
                    .flatten().filter_map(|c| c.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>().join("")).unwrap_or_default());
        let mut tool_calls = Vec::new();
        if let Some(items) = resp.get("output").and_then(|o| o.as_array()) {
            for i in items.iter().filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("function_call")) {
                tool_calls.push(json!({"id":i.get("call_id").cloned().unwrap_or(json!("call_1")),
                    "type":"function","function":{"name":i.get("name").cloned().unwrap_or(json!("")),
                    "arguments":i.get("arguments").cloned().unwrap_or(json!("{}"))}}));
            }
        }
        let finish = if tool_calls.is_empty() { "stop" } else { "tool_calls" };
        let mut message = json!({"role":"assistant","content":text});
        if !tool_calls.is_empty() { message["tool_calls"] = Value::Array(tool_calls); }
        return json!({"id":resp.get("id").cloned().unwrap_or(json!("chatcmpl-resp")),
            "object":"chat.completion","model":target.model,
            "choices":[{"index":0,"message":message,"finish_reason":finish}],
            "usage":{"prompt_tokens":resp.pointer("/usage/input_tokens").cloned().unwrap_or(json!(0)),
                     "completion_tokens":resp.pointer("/usage/output_tokens").cloned().unwrap_or(json!(0))}});
    }
    match target.format.as_str() {
        "anthropic" => translate::anthropic_to_openai(resp, &target.model),
        "gemini" => translate::gemini_to_openai(resp, &target.model),
        "ollama" if !target.base_url.trim_end_matches('/').ends_with("/chat/completions") => translate::ollama_to_openai(resp, &target.model),
        _ => resp.clone(),
    }
}

fn apply_auth(_st: &Shared, req: reqwest::RequestBuilder, target: &Target, key: &str) -> reqwest::RequestBuilder {
    let mut req = req.header(header::ACCEPT, "application/json, text/event-stream");
    for (k, v) in &target.extra_headers {
        let lk = k.to_ascii_lowercase();
        if matches!(lk.as_str(), "host" | "content-length" | "connection" | "transfer-encoding") { continue; }
        // Header lama yang namanya tidak sah dilewati, bukan panik.
        if !valid_header_name(k) || !valid_header_value(v) { continue; }
        req = req.header(k, v);
    }
    if key.is_empty() { return req; }
    match target.format.as_str() {
        "anthropic" => {
            req = req.header("x-api-key", key).header("anthropic-version", "2023-06-01");
            // Gateway Anthropic-compatible pihak ketiga (GLM/Kimi/MiniMax)
            // sebagian membaca Bearer, kirim keduanya seperti 9Router.
            if !target.base_url.contains("api.anthropic.com") {
                req = req.header(header::AUTHORIZATION, format!("Bearer {}", key));
            }
            req
        }
        "gemini" => req.header("x-goog-api-key", key),
        _ => req.header(header::AUTHORIZATION, format!("Bearer {}", key)),
    }
}

/// Agregasi SSE upstream (OpenAI chunk atau Anthropic event) jadi
/// completion. Semua choices (n>1) dipertahankan per index.
fn aggregate_sse(text: &str, model: &str) -> Option<Value> {
    // Per choice: (content, tool_calls, tool_args, finish)
    let mut acc: Vec<(String, Vec<Value>, Vec<String>, String)> = Vec::new();
    let ensure = |acc: &mut Vec<(String, Vec<Value>, Vec<String>, String)>,
                      idx: usize| {
        while acc.len() <= idx {
            acc.push((String::new(), Vec::new(), Vec::new(), "stop".into()));
        }
    };
    let mut usage_parts: (Option<i64>, Option<i64>, Option<i64>) =
        (None, None, None);
    let mut id = "chatcmpl-sse".to_string();
    let mut saw = false;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" || data.is_empty() { continue; }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        if v.get("error").is_some() && v.get("choices").is_none() { return None; }
        if v.get("type").and_then(|t| t.as_str()) == Some("error") { return None; }
        saw = true;
        if let Some(i) = v.get("id").and_then(|x| x.as_str()) { id = i.to_string(); }
        match v.get("type").and_then(|t| t.as_str()) {
            Some("content_block_delta") => {
                ensure(&mut acc, 0);
                if let Some(t) = v.pointer("/delta/text").and_then(|x| x.as_str()) {
                    acc[0].0.push_str(t);
                }
                continue;
            }
            Some("message_delta") => {
                if let Some(u) = v.pointer("/usage/output_tokens")
                    .and_then(|x| x.as_i64()).filter(|n| *n >= 0) {
                    usage_parts.1 = Some(u);
                }
                continue;
            }
            Some("message_start") => {
                if let Some(u) = v.pointer("/message/usage/input_tokens")
                    .and_then(|x| x.as_i64()).filter(|n| *n >= 0) {
                    usage_parts.0 = Some(u);
                }
                continue;
            }
            _ => {}
        }
        // Usage parsial (total/prompt/completion saja) digabung
        // per komponen, tidak dibuang dan tidak dilengkapi nol.
        let parts = reported_usage_components(&v);
        if parts.0.is_some() { usage_parts.0 = parts.0; }
        if parts.1.is_some() { usage_parts.1 = parts.1; }
        if parts.2.is_some() { usage_parts.2 = parts.2; }
        if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
            for (pos, choice) in choices.iter().enumerate() {
                let idx = (choice.get("index").and_then(|x| x.as_u64())
                    .unwrap_or(pos as u64) as usize).min(128);
                ensure(&mut acc, idx);
                if let Some(t) = choice.pointer("/delta/content")
                    .and_then(|x| x.as_str()) {
                    acc[idx].0.push_str(t);
                }
                if let Some(t) = choice.pointer("/message/content")
                    .and_then(|x| x.as_str()) {
                    if acc[idx].0.is_empty() { acc[idx].0.push_str(t); }
                }
                if let Some(calls) = choice.pointer("/delta/tool_calls")
                    .and_then(|x| x.as_array()) {
                    for c in calls {
                        let ti = (c.get("index").and_then(|x| x.as_u64())
                            .unwrap_or(0) as usize).min(64);
                        while acc[idx].1.len() <= ti {
                            acc[idx].1.push(json!({"id":"","type":"function",
                                "function":{"name":"","arguments":""}}));
                            acc[idx].2.push(String::new());
                        }
                        if let Some(i) = c.get("id").and_then(|x| x.as_str()) {
                            if !i.is_empty() { acc[idx].1[ti]["id"] = json!(i); }
                        }
                        if let Some(n) = c.pointer("/function/name")
                            .and_then(|x| x.as_str()) {
                            if !n.is_empty() {
                                acc[idx].1[ti]["function"]["name"] = json!(n);
                            }
                        }
                        if let Some(a) = c.pointer("/function/arguments")
                            .and_then(|x| x.as_str()) {
                            acc[idx].2[ti].push_str(a);
                        }
                    }
                }
                if let Some(f) = choice.get("finish_reason")
                    .and_then(|x| x.as_str()) {
                    acc[idx].3 = f.to_string();
                }
            }
        }
    }
    if !saw { return None; }
    if acc.is_empty() { ensure(&mut acc, 0); }
    let mut choices = Vec::new();
    for (idx, (content, mut tool_calls, tool_args, mut finish))
        in acc.into_iter().enumerate() {
        for (i, args) in tool_args.into_iter().enumerate() {
            if let Some(tc) = tool_calls.get_mut(i) {
                tc["function"]["arguments"] = json!(args);
            }
        }
        if !tool_calls.is_empty() && finish == "stop" {
            finish = "tool_calls".into();
        }
        let mut message = json!({"role":"assistant","content":content});
        if !tool_calls.is_empty() {
            message["tool_calls"] = Value::Array(tool_calls);
        }
        choices.push(json!({"index":idx,"message":message,
            "finish_reason":finish}));
    }
    let mut out = json!({"id":id,"object":"chat.completion","model":model,
        "choices":choices});
    // Usage hanya disertakan bila upstream benar-benar
    // melaporkannya, dan hanya komponen yang dilaporkan, supaya
    // jalur tanpa/parsial usage terdeteksi dan di-floor per
    // komponen ke reservasi.
    if usage_parts.0.is_some() || usage_parts.1.is_some()
        || usage_parts.2.is_some() {
        let mut usage = json!({});
        if let Some(n) = usage_parts.0 { usage["prompt_tokens"] = json!(n); }
        if let Some(n) = usage_parts.1 { usage["completion_tokens"] = json!(n); }
        if let Some(n) = usage_parts.2 { usage["total_tokens"] = json!(n); }
        out["usage"] = usage;
    }
    Some(out)
}

/// Error upstream diteruskan jelas: status asli, pesan asli, provider, model.
fn upstream_error_response(target: &Target, status: u16, text: &str) -> (u16, Value) {
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    let msg = parsed.pointer("/error/message").and_then(|m| m.as_str())
        .or_else(|| parsed.get("message").and_then(|m| m.as_str()))
        .or_else(|| parsed.get("msg").and_then(|m| m.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| text.chars().take(400).collect());
    let code = parsed.pointer("/error/code").cloned()
        .or_else(|| parsed.pointer("/error/type").cloned())
        .unwrap_or(json!("upstream_error"));
    let etype = parsed.pointer("/error/type").and_then(|t| t.as_str()).unwrap_or("upstream_error").to_string();
    (status, json!({"error":{
        "message": redact_secrets(&format!("[{}/{}] upstream HTTP {}: {}", target.prefix, target.model, status, msg)),
        "type": etype, "code": code,
        "provider": target.provider_id, "model": format!("{}/{}", target.prefix, target.model),
        "upstream_status": status}}))
}

fn sse_from_completion(completion: &Value) -> Response {
    let model = completion.get("model").and_then(|m| m.as_str())
        .unwrap_or("").to_string();
    let id = completion.get("id").and_then(|m| m.as_str())
        .unwrap_or("chatcmpl-local").to_string();
    let choices = completion.get("choices").and_then(|c| c.as_array())
        .cloned().unwrap_or_default();
    let mut payload = String::new();
    let chunk = |index: usize, delta: Value, finish: Value| -> String {
        format!("data: {}\n\n", json!({"id":id,
            "object":"chat.completion.chunk","model":model,
            "choices":[{"index":index,"delta":delta,
                        "finish_reason":finish}]}))
    };
    if choices.is_empty() {
        payload.push_str(&chunk(0, json!({"role":"assistant","content":""}),
            Value::Null));
        payload.push_str(&chunk(0, json!({}), json!("stop")));
    }
    for (pos, choice) in choices.iter().enumerate() {
        let index = choice.get("index").and_then(|i| i.as_u64())
            .unwrap_or(pos as u64) as usize;
        let text = choice.pointer("/message/content")
            .and_then(|c| c.as_str()).unwrap_or("");
        payload.push_str(&chunk(index,
            json!({"role":"assistant","content":""}), Value::Null));
        if !text.is_empty() {
            payload.push_str(&chunk(index, json!({"content":text}),
                Value::Null));
        }
        if let Some(tc) = choice.pointer("/message/tool_calls") {
            payload.push_str(&chunk(index, json!({"tool_calls":tc}),
                Value::Null));
        }
        let finish = choice.get("finish_reason").cloned()
            .unwrap_or(json!("stop"));
        payload.push_str(&chunk(index, json!({}), finish));
    }
    payload.push_str("data: [DONE]\n\n");
    Response::builder().status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(payload)).unwrap()
}

struct UsageRecorder {
    st: Shared, target: Target, key: PoolKey, started: Instant, gw: i64,
    reservation: (i64, f64),
    est_prompt: i64,
    est_total: i64,
    inner: Mutex<(Vec<u8>, Option<i64>, Option<i64>, bool, i64,
                  Option<i64>)>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}
impl UsageRecorder {
    fn feed(&self, chunk: &[u8]) {
        let mut g = lock(&self.inner);
        g.0.extend_from_slice(chunk);
        while let Some(pos) = g.0.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = g.0.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line);
            let Some(data) = text.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" || data.is_empty() { continue; }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if v.get("error").is_some() && v.get("choices").is_none() { g.3 = true; }
                // Semua choices dihitung (n>1), bukan choice 0 saja.
                if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
                    for choice in choices {
                        if let Some(delta) = choice.pointer("/delta/content")
                            .and_then(|c| c.as_str()) {
                            g.4 += delta.chars().count() as i64;
                        }
                        if let Some(calls) = choice.pointer("/delta/tool_calls")
                            .and_then(|c| c.as_array()) {
                            for call in calls {
                                if let Some(a) = call.pointer("/function/arguments")
                                    .and_then(|x| x.as_str()) {
                                    g.4 += a.chars().count() as i64;
                                }
                            }
                        }
                    }
                }
                let parts = reported_usage_components(&v);
                if parts.0.is_some() { g.1 = parts.0; }
                if parts.1.is_some() { g.2 = parts.1; }
                if parts.2.is_some() { g.5 = parts.2; }
            }
        }
        if g.0.len() > 1024 * 1024 { g.0.clear(); }
    }
}
impl Drop for UsageRecorder {
    fn drop(&mut self) {
        let (rep_in, rep_out, had_error, rep_total) = {
            let g = lock(&self.inner); (g.1, g.2, g.3, g.5) };
        let (tin, tout) = if had_error {
            (rep_in.unwrap_or(0), rep_out.unwrap_or(0))
        } else {
            // Tanpa usage atau usage parsial (total/prompt saja):
            // floor per komponen ke estimasi + reservasi penuh
            // supaya limit gateway tidak dilewati lewat streaming.
            let out_chars = { lock(&self.inner).4 };
            reconcile_usage((rep_in, rep_out, rep_total),
                self.est_prompt, (out_chars / 4).max(1),
                self.reservation.0.max(self.est_total))
        };
        record_result_gw(&self.st, &self.target, &self.key, if had_error { 502 } else { 200 },
            self.started.elapsed().as_millis() as i64, tin, tout, None, self.gw);
        release_gateway_reservation(&self.st, self.gw, self.reservation);
        let _ = self.permit.take();
    }
}

/// Inti chat: coba target berurutan, fallback sesuai klasifikasi error.
async fn run_chat(st: &Shared, mut body: Value) -> Response {
    if encryption_locked(st) { return locked_response(); }
    normalize_output_limit(&mut body);
    let settings = load_settings(st);
    if settings.pxpipe_enabled { rtk::pxpipe_request(&mut body); }
    if settings.rtk_enabled { rtk::compress_request(&mut body); }
    let mut inject = String::new();
    if settings.caveman_enabled { inject.push_str(rtk::CAVEMAN_PROMPT); }
    if settings.ponytail_enabled { if !inject.is_empty() { inject.push('\n'); } inject.push_str(rtk::PONYTAIL_PROMPT); }
    if !inject.is_empty() {
        if let Some(msgs) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
            msgs.insert(0, json!({"role":"system","content":inject}));
        }
    }
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let want_stream = body.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    if let Some(err) = check_model(st, &model) {
        log_console(st, "", &model, 404, "model_not_found");
        return err;
    }
    let restrictions = current_restrictions(st);
    let targets: Vec<Target> = expand_targets_restricted(st, &model, restrictions.as_ref())
        .into_iter().filter(|t| target_catalog_ok(st, t)).collect();
    if targets.is_empty() {
        log_console(st, "", &model, 404, "model_not_found: target kosong/terlarang");
        return (StatusCode::NOT_FOUND, Json(json!({"error":{"message":format!("Model {} tidak ada. Lihat GET /v1/models", model),"type":"invalid_request_error","code":"model_not_found"}}))).into_response();
    }
    let deadline = Instant::now() + std::time::Duration::from_secs(240);
    let mut attempts = 0usize;
    let mut last_status = 502u16;
    let mut last_body = json!({"error":{"message":"Semua target gagal","type":"upstream_error","code":"upstream_error"}});
    'targets: for target in &targets {
        if Instant::now() >= deadline || attempts >= 32 { break; }
        if let Err(e) = validate_base_url(&target.base_url) {
            last_status = 502;
            last_body = json!({"error":{"message":format!("[{}/{}] base_url tidak valid: {}", target.prefix, target.model, e),
                "type":"upstream_error","code":"bad_base_url","provider":target.provider_id}});
            continue;
        }
        let pick = pick_pool(st, target);
        let keys = pick.keys.clone();
        if keys.is_empty() {
            let (status, body_err, log_msg) = pool_empty_error(target, &pick);
            last_status = status;
            last_body = body_err;
            log_console(st, &target.provider_id, &target.model, status as i64, log_msg);
            term_log(format!("[chat] provider={} model={} status={} pool kosong/cooldown", target.provider_id, target.model, last_status));
            continue;
        }
        // Body upstream dibangun sekali per target, bukan clone per key.
        let (url0, mut upstream_body) = upstream_request(target, &body);
        let passthrough_stream = want_stream && target.format == "openai"
            && !url0.ends_with("/responses");
        if passthrough_stream {
            upstream_body["stream"] = json!(true);
            let mut opts = upstream_body.get("stream_options").cloned().unwrap_or(json!({}));
            opts["include_usage"] = json!(true);
            upstream_body["stream_options"] = opts;
        } else {
            upstream_body["stream"] = json!(false);
            if let Some(obj) = upstream_body.as_object_mut() { obj.remove("stream_options"); }
        }
        for key in &keys {
            if Instant::now() >= deadline || attempts >= 32 { break 'targets; }
            if !reserve_pool_key(st, key) { continue; }
            attempts += 1;
            let started = Instant::now();
            let remaining = deadline.saturating_duration_since(Instant::now());
            let permit = match tokio::time::timeout(remaining.min(std::time::Duration::from_secs(30)),
                st.upstream_sem.clone().acquire_owned()).await {
                Ok(Ok(p)) => p,
                _ => {
                    last_status = 503;
                    last_body = json!({"error":{"message":"Gateway sibuk, terlalu banyak request bersamaan. Coba lagi sebentar.","type":"rate_limit_error","code":"gateway_busy"}});
                    break 'targets;
                }
            };
            let url = url0.clone();
            let req = apply_auth(st, st.client.post(&url), target, &key.api_key);
            let req = req.timeout(remaining.min(std::time::Duration::from_secs(180))).json(&upstream_body);
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let ctype = resp.headers().get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                    let retry_after = parse_retry_after(
                        resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), status);
                    if (200..300).contains(&status) {
                        if passthrough_stream && ctype.contains("text/event-stream") {
                            term_log(format!("[chat] provider={} key={} model={} status={} stream passthrough",
                                target.provider_id, key.label, target.model, status));
                            let recorder = Arc::new(UsageRecorder {
                                st: st.clone(), target: target.clone(), key: key.clone(),
                                started, gw: current_gateway(),
                                reservation: current_gateway_reservation(),
                                est_prompt: estimate_prompt_tokens(&body),
                                est_total: estimate_tokens(&body),
                                inner: Mutex::new((Vec::new(), None, None, false, 0, None)),
                                permit: Some(permit),
                            });
                            let rec = recorder.clone();
                            let stream = resp.bytes_stream().map(move |c| {
                                match &c { Ok(bytes) => rec.feed(bytes), Err(_) => {} }
                                c.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
                            });
                            // Recorder hidup selama stream hidup lewat closure di atas;
                            // drop-nya mencatat usage akhir dan melepas reservasi.
                            let _ = &recorder;
                            return Response::builder().status(200)
                                .header(header::CONTENT_TYPE, "text/event-stream")
                                .header(header::CACHE_CONTROL, "no-cache")
                                .header("x-router-passthrough", "1")
                                .body(Body::from_stream(stream)).unwrap();
                        }
                        let bytes = match read_body_limited(resp, 32 * 1024 * 1024).await {
                            Ok(b) => b,
                            Err(e) => {
                                record_result(st, target, key, 502, started.elapsed().as_millis() as i64, 0, 0, None);
                                last_status = 502;
                                last_body = json!({"error":{"message":format!("[{}/{}] {}", target.prefix, target.model, e),
                                    "type":"upstream_error","code":"upstream_body_too_large","provider":target.provider_id}});
                                continue;
                            }
                        };
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        let parsed: Value = serde_json::from_str(&text).ok()
                            .or_else(|| aggregate_sse(&text, &target.model))
                            .unwrap_or(json!({"raw":text}));
                        // Sukses palsu: HTTP 200 tapi body error / tanpa choices.
                        let fake_success = parsed.get("raw").is_some()
                            || (parsed.get("error").is_some() && parsed.get("choices").is_none() && parsed.get("output").is_none());
                        if fake_success {
                            record_result(st, target, key, 502, started.elapsed().as_millis() as i64, 0, 0, None);
                            last_status = 502;
                            last_body = json!({"error":{"message":redact_secrets(&format!("[{}/{}] upstream HTTP {} tapi respons error/tidak terparse: {}",
                                target.prefix, target.model, status, text.chars().take(300).collect::<String>())),
                                "type":"upstream_error","code":"bad_upstream_response","provider":target.provider_id}});
                            term_log(format!("[chat] provider={} model={} status={} sukses palsu ditolak", target.provider_id, target.model, status));
                            continue;
                        }
                        let completion = convert_response(target, &parsed);
                        let has_choices = completion.get("choices").and_then(|c| c.as_array())
                            .map(|a| !a.is_empty()).unwrap_or(false);
                        if !has_choices {
                            record_result(st, target, key, 502, started.elapsed().as_millis() as i64, 0, 0, None);
                            last_status = 502;
                            last_body = json!({"error":{"message":format!("[{}/{}] upstream HTTP {} tanpa choices", target.prefix, target.model, status),
                                "type":"upstream_error","code":"bad_upstream_response","provider":target.provider_id}});
                            continue;
                        }
                        // Usage lengkap dipercaya; tanpa usage atau
                        // parsial (total/prompt/completion saja)
                        // floor per komponen ke estimasi semua
                        // choices + reservasi penuh.
                        let (tin, tout) = reconcile_usage(
                            reported_usage_components(&parsed),
                            estimate_prompt_tokens(&body),
                            estimate_completion_tokens(&completion),
                            current_gateway_reservation().0
                                .max(estimate_tokens(&body)));
                        record_result(st, target, key, status, started.elapsed().as_millis() as i64, tin, tout, None);
                        term_log(format!("[chat] provider={} key={} model={} status={} {}ms tokens={}/{}",
                            target.provider_id, key.label, target.model, status, started.elapsed().as_millis(), tin, tout));
                        if want_stream { return sse_from_completion(&completion); }
                        return (StatusCode::OK, Json(completion)).into_response();
                    }
                    let bytes = read_body_limited(resp, 1024 * 1024).await.unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    record_result(st, target, key, status, started.elapsed().as_millis() as i64, 0, 0, retry_after);
                    let (st_code, err_body) = upstream_error_response(target, status, &text);
                    last_status = st_code;
                    last_body = err_body;
                    term_log(format!("[chat] provider={} key={} model={} status={} upstream error",
                        target.provider_id, key.label, target.model, status));
                    if classify(status) == ErrClass::Fatal {
                        // Fatal: berhenti coba key lain untuk target ini,
                        // lanjut target combo berikutnya bila ada.
                        if targets.len() == 1 {
                            return (StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                                    Json(last_body)).into_response();
                        }
                        break;
                    }
                }
                Err(e) => {
                    record_result(st, target, key, 0, started.elapsed().as_millis() as i64, 0, 0, None);
                    last_status = 502;
                    last_body = json!({"error":{"message":redact_secrets(&format!("[{}/{}] gagal koneksi upstream: {}", target.prefix, target.model, e)),
                        "type":"upstream_error","code":"connection_failed","provider":target.provider_id}});
                    term_log(format!("[chat] provider={} model={} gagal koneksi", target.provider_id, target.model));
                }
            }
            drop(permit);
        }
    }
    (StatusCode::from_u16(last_status).unwrap_or(StatusCode::BAD_GATEWAY), Json(last_body)).into_response()
}
/// Field batas output yang dikenal semua format (OpenAI, Responses,
/// Anthropic, Gemini). Nilai di luar 1..=1_000_000 atau bukan integer
/// ditolak: max_tokens negatif/nol/string/float tidak boleh lolos
/// jadi estimasi kecil lalu upstream menafsirkannya tanpa batas.
const MAX_TOKEN_FIELDS: &[&str] = &[
    "max_tokens", "max_completion_tokens", "max_output_tokens",
    "maxOutputTokens", "maxTokens", "num_predict",
    // Alias lama/provider lain yang upstream bisa tafsirkan sebagai
    // batas output: wajib divalidasi + dinormalisasi, tidak boleh
    // diteruskan mentah menembus hardcap estimasi.
    "max_new_tokens", "max_tokens_to_sample", "max_length",
];
const MAX_TOKEN_POINTERS: &[&str] = &[
    "/generationConfig/maxOutputTokens",
    "/generationConfig/max_output_tokens",
    "/generationConfig/maxTokens",
    "/generation_config/maxOutputTokens",
    "/generation_config/max_output_tokens",
    "/options/num_predict",
    "/inferenceConfig/maxTokens",
    "/inferenceConfig/max_tokens",
    "/generationConfig/max_new_tokens",
    "/generationConfig/max_length",
    "/generation_config/max_new_tokens",
    "/parameters/max_new_tokens",
    "/parameters/max_length",
    "/parameters/max_tokens_to_sample",
];
fn valid_positive_int(v: &Value, max: i64) -> Option<i64> {
    let n = v.as_i64().or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))?;
    if (1..=max).contains(&n) { Some(n) } else { None }
}
/// Pengali hasil bentuk bersarang/alias format lain: HF
/// parameters.best_of/num_return_sequences, Gemini
/// generationConfig.candidateCount, Replicate input.*, dan
/// *.n bersarang (parameters.n, options.n, config.n, dst).
/// Semuanya membangkitkan (dan menagih) hasil sebanyak itu,
/// jadi wajib divalidasi dan ikut pengali estimasi hardcap.
/// Alias non-input dibuang/dikanoniskan ke n/best_of atas
/// sebelum diteruskan supaya upstream tidak menafsirkannya di
/// luar estimasi (atau mengalikannya dengan n atas); input.*
/// native media dipertahankan apa adanya dan tidak dipromosikan
/// ke n atas, supaya tidak terjadi pengali ganda.
const MULTIPLIER_PARENTS: &[&str] = &[
    "", "input", "parameters", "generationConfig",
    "generation_config", "options", "inferenceConfig", "config",
    "request", "input/parameters", "input/generationConfig",
    "input/generation_config", "input/options", "input/config",
];
const N_MULTIPLIER_FIELDS: &[&str] = &[
    "n", "candidateCount", "candidate_count",
    "num_return_sequences", "numReturnSequences",
];
const BEST_OF_FIELDS: &[&str] = &["best_of", "bestOf"];
/// Jumlah hasil media alias n, snake_case dan camelCase:
/// num_images/numImages, num_outputs/numOutputs,
/// num_videos/numVideos, imageCount/sampleCount, dst (atas,
/// input Replicate, parameters, config). Ikut pengali estimasi
/// media dan divalidasi sama seperti n; field-nya sendiri
/// native endpoint media jadi tidak dibuang/dikanoniskan.
const MEDIA_COUNT_FIELDS: &[&str] = &[
    "num_images", "numImages", "num_outputs", "numOutputs",
    "num_videos", "numVideos", "image_count", "imageCount",
    "sample_count", "sampleCount", "num_samples", "numSamples",
    "output_count", "outputCount",
];
/// Field durasi detik dan milidetik, snake_case dan camelCase.
const DURATION_SECONDS_FIELDS: &[&str] = &[
    "duration", "duration_seconds", "durationSeconds",
    "duration_secs", "durationSecs", "duration_sec", "durationSec",
    "length_seconds", "lengthSeconds", "video_duration",
    "videoDuration", "audio_duration", "audioDuration", "seconds",
];
const DURATION_MS_FIELDS: &[&str] = &[
    "duration_ms", "durationMs", "duration_millis",
    "durationMillis", "duration_milliseconds",
    "durationMilliseconds",
];
fn nested_field<'a>(body: &'a Value, parent: &str, field: &str)
    -> Option<&'a Value> {
    if parent.is_empty() {
        body.get(field)
    } else {
        body.pointer(&format!("/{}/{}", parent, field))
    }
}
fn multiplier_max(body: &Value, fields: &[&str],
                  include_input: bool) -> Option<i64> {
    let mut best: Option<i64> = None;
    for parent in MULTIPLIER_PARENTS {
        if !include_input
            && (*parent == "input" || parent.starts_with("input/")) {
            continue;
        }
        for field in fields {
            if let Some(v) = nested_field(body, parent, field)
                .and_then(|v| valid_positive_int(v, 128)) {
                best = Some(best.map(|b| b.max(v)).unwrap_or(v));
            }
        }
    }
    best
}
/// Pengali media efektif: max(generation_n, jumlah hasil media).
fn media_multiplier(body: &Value) -> i64 {
    generation_n(body)
        .max(multiplier_max(body, MEDIA_COUNT_FIELDS, true)
            .unwrap_or(1))
}
/// Validasi n dan max_tokens semua jalur generasi (chat, responses,
/// messages, compact, media). Pengali wajib integer 1..=128 di
/// semua bentuknya (atas, input.*, *.n bersarang, camelCase
/// media); durasi wajib >0 dan <=24 jam; max_* wajib integer
/// 1..=1_000_000 bila ada. Null dianggap tidak diisi.
fn validate_generation_params(body: &Value) -> Result<(), Response> {
    let bad = |field: &str| -> Response {
        (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":format!("{} tidak valid: harus integer dalam rentang yang diterima", field),
            "type":"invalid_request_error","code":"invalid_generation_params",
            "param":field}}))).into_response()
    };
    for parent in MULTIPLIER_PARENTS {
        for field in N_MULTIPLIER_FIELDS.iter()
            .chain(BEST_OF_FIELDS).chain(MEDIA_COUNT_FIELDS) {
            if let Some(v) = nested_field(body, parent, field) {
                if !v.is_null() && valid_positive_int(v, 128).is_none() {
                    let name = if parent.is_empty() {
                        field.to_string()
                    } else { format!("{}.{}", parent, field) };
                    return Err(bad(&name));
                }
            }
        }
    }
    // Durasi menentukan yang ditagih: negatif/nol/string rusak/
    // lebih dari 24 jam ditolak di semua aliasnya (duration,
    // durationSeconds, durationMs, input.duration, dst), bukan
    // diestimasi kecil lalu diteruskan mentah.
    for parent in MULTIPLIER_PARENTS.iter().chain(["usage"].iter()) {
        for (fields, is_ms) in [(DURATION_SECONDS_FIELDS, false),
                                (DURATION_MS_FIELDS, true)] {
            for field in fields {
                if let Some(v) = nested_field(body, parent, field) {
                    if v.is_null() { continue; }
                    let secs = if is_ms {
                        duration_ms_raw_seconds(v)
                    } else {
                        duration_raw_seconds(v)
                    };
                    if secs.map(|x| !(x > 0.0 && x <= 86_400.0))
                        .unwrap_or(true) {
                        let name = if parent.is_empty() {
                            field.to_string()
                        } else { format!("{}.{}", parent, field) };
                        return Err(bad(&name));
                    }
                }
            }
        }
    }
    for field in MAX_TOKEN_FIELDS {
        if let Some(v) = body.get(field) {
            if !v.is_null() && valid_positive_int(v, 1_000_000).is_none() {
                return Err(bad(field));
            }
        }
    }
    // Bentuk bersarang Gemini/Ollama/Bedrock.
    for pointer in MAX_TOKEN_POINTERS {
        if let Some(v) = body.pointer(pointer) {
            if !v.is_null() && valid_positive_int(v, 1_000_000).is_none() {
                return Err(bad(pointer.trim_start_matches('/')));
            }
        }
    }
    Ok(())
}
fn generation_n(body: &Value) -> i64 {
    // Pengali hasil yang benar-benar dibangkitkan upstream:
    // max semua bentuk n/best_of/alias di semua parent, bukan
    // n atas saja.
    multiplier_max(body, N_MULTIPLIER_FIELDS, true).unwrap_or(1)
        .max(multiplier_max(body, BEST_OF_FIELDS, true).unwrap_or(1))
}
/// Kanonisasi alias pengali non-input ke n/best_of atas lalu
/// buang bentuk aliasnya (candidateCount/num_return_sequences/
/// parameters.n -> n, parameters.best_of/bestOf -> best_of),
/// supaya upstream format apa pun hanya melihat satu pengali
/// yang sudah dihitung estimasi. input.* native dipertahankan
/// dan tidak dipromosikan (sudah ikut estimasi apa adanya).
fn canonicalize_multipliers(body: &mut Value) {
    let n_alias = multiplier_max(body, N_MULTIPLIER_FIELDS, false);
    let best_alias = multiplier_max(body, BEST_OF_FIELDS, false);
    if let Some(obj) = body.as_object_mut() {
        for field in ["candidateCount", "candidate_count",
                      "num_return_sequences", "numReturnSequences",
                      "bestOf"] {
            obj.remove(field);
        }
        for parent in ["generationConfig", "generation_config",
                       "options", "inferenceConfig", "parameters",
                       "config", "request"] {
            if let Some(inner) = obj.get_mut(parent)
                .and_then(|v| v.as_object_mut()) {
                for field in N_MULTIPLIER_FIELDS.iter()
                    .chain(BEST_OF_FIELDS) {
                    inner.remove(*field);
                }
            }
        }
        if let Some(alias) = n_alias {
            let n = obj.get("n")
                .and_then(|v| valid_positive_int(v, 128)).unwrap_or(1);
            if alias > n { obj.insert("n".to_string(), json!(alias)); }
        }
        if let Some(alias) = best_alias {
            let best_of = obj.get("best_of")
                .and_then(|v| valid_positive_int(v, 128)).unwrap_or(1);
            if alias > best_of {
                obj.insert("best_of".to_string(), json!(alias));
            }
        }
    }
}
fn estimate_tokens(body: &Value) -> i64 {
    let prompt = body.to_string().len() as i64 / 4;
    // Batas efektif = alias terkecil (yang diteruskan ke upstream
    // sesudah normalisasi), bukan terbesar.
    let out = translate::client_output_limit(body).unwrap_or(4096);
    // Hard cap: n completion masing-masing bisa menghasilkan
    // max_tokens, jadi estimasi output dikalikan n. Tanpa clamp
    // total 1 juta yang dulu menembus limit di atas itu.
    prompt.saturating_add(out.saturating_mul(generation_n(body))).max(1)
}
/// Normalisasi batas output body pivot ke satu field kanonis
/// (max_completion_tokens bila klien memakainya, selain itu
/// max_tokens) bernilai alias terkecil, alias lain dibuang supaya
/// upstream format apa pun tidak menafsirkan alias yang lebih besar
/// (termasuk max_new_tokens/max_tokens_to_sample/max_length dan
/// bentuk bersarangnya). Tanpa batas apa pun, default 4096
/// diinjeksikan: estimasi hardcap mengasumsikan 4096, jadi upstream
/// chat semua format wajib menerima batas yang sama, bukan bebas
/// membangkitkan tanpa batas. best_of <= n redundan dibuang;
/// best_of > n dipertahankan (estimasi sudah mengalikannya).
fn normalize_output_limit(body: &mut Value) {
    normalize_output_limit_inner(body, true);
}
/// Varian media: alias dibuang/dikanoniskan tanpa menginjeksi
/// max_tokens ke endpoint media yang tidak mengenalnya.
fn normalize_output_limit_inner(body: &mut Value, inject_default: bool) {
    // Alias pengali bersarang dikanoniskan/dibuang di semua jalur,
    // termasuk media tanpa batas output.
    canonicalize_multipliers(body);
    let limit = translate::client_output_limit(body);
    if limit.is_none() && !inject_default {
        // Tetap buang alias bernilai null/rusak bentuk bersarang
        // supaya tidak diteruskan mentah.
        if let Some(obj) = body.as_object_mut() {
            for field in MAX_TOKEN_FIELDS { obj.remove(*field); }
            strip_nested_output_aliases(obj);
            // best_of <= n redundan juga di jalur media.
            let n = obj.get("n")
                .and_then(|v| valid_positive_int(v, 128)).unwrap_or(1);
            let best_of = obj.get("best_of")
                .and_then(|v| valid_positive_int(v, 128));
            if best_of.map(|b| b <= n).unwrap_or(false) {
                obj.remove("best_of");
            }
        }
        return;
    }
    let limit = limit.unwrap_or(4096);
    let keep_completion = body.get("max_completion_tokens")
        .map(|v| !v.is_null()).unwrap_or(false);
    let n = body.get("n").and_then(|v| valid_positive_int(v, 128)).unwrap_or(1);
    let best_of = body.get("best_of")
        .and_then(|v| valid_positive_int(v, 128));
    if let Some(obj) = body.as_object_mut() {
        for field in MAX_TOKEN_FIELDS { obj.remove(*field); }
        strip_nested_output_aliases(obj);
        if best_of.map(|b| b <= n).unwrap_or(false) {
            obj.remove("best_of");
        }
        obj.insert(if keep_completion { "max_completion_tokens" }
                   else { "max_tokens" }.to_string(), json!(limit));
    }
}
fn strip_nested_output_aliases(
    obj: &mut serde_json::Map<String, Value>) {
    for parent in ["generationConfig", "generation_config",
                   "options", "inferenceConfig", "parameters"] {
        if let Some(inner) = obj.get_mut(parent)
            .and_then(|v| v.as_object_mut()) {
            for field in ["maxOutputTokens", "max_output_tokens",
                          "maxTokens", "max_tokens", "num_predict",
                          "max_new_tokens", "max_tokens_to_sample",
                          "max_length"] {
                inner.remove(field);
            }
        }
    }
}
async fn chat_completions(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = validate_generation_params(&body) { return r; }
    let model = body.get("model").and_then(|m| m.as_str()).map(|s| s.to_string());
    let est = estimate_tokens(&body);
    let (gw, reservation) = match gateway_auth_reserve(&st, &headers, Some(model.as_deref().unwrap_or("")), est) {
        Ok(v) => v, Err(r) => return r };
    let mut resp = GATEWAY_RESERVATION.scope(reservation,
        GATEWAY_KEY_ID.scope(gw, run_chat(&st, body))).await;
    if resp.headers_mut().remove("x-router-passthrough").is_none() {
        release_gateway_reservation(&st, gw, reservation);
    }
    resp
}

/// OpenAI Responses API: POST /v1/responses.
/// Diterjemahkan ke chat completions internal, jadi semua provider jalan.
async fn responses(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = validate_generation_params(&body) { return r; }
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let est = estimate_tokens(&body);
    let (gw, reservation) = match gateway_auth_reserve(&st, &headers, Some(&model), est) {
        Ok(v) => v, Err(r) => return r };
    let want_stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut chat = translate::responses_to_chat(&body);
    chat["stream"] = json!(false);
    let resp = GATEWAY_RESERVATION.scope(reservation,
        GATEWAY_KEY_ID.scope(gw, run_chat(&st, chat))).await;
    release_gateway_reservation(&st, gw, reservation);
    if resp.status() != StatusCode::OK { return resp; }
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap_or_default();
    let completion: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    let resp_id = format!("resp_{}", rand_base62(24).to_lowercase());
    let created = now_secs();
    let response_obj = translate::chat_to_responses(&completion, &model, &resp_id, created);
    if !want_stream {
        return (StatusCode::OK, Json(response_obj)).into_response();
    }
    // Streaming event Responses.
    let mut payload = String::new();
    let mut seq = 0u64;
    let mut ev = |payload: &mut String, name: &str, mut data: Value| {
        data["type"] = json!(name);
        data["sequence_number"] = json!(seq);
        seq += 1;
        payload.push_str(&format!("event: {}\ndata: {}\n\n", name, data));
    };
    let mut created_obj = response_obj.clone();
    created_obj["status"] = json!("in_progress");
    created_obj["output"] = json!([]);
    ev(&mut payload, "response.created", json!({"response":created_obj}));
    ev(&mut payload, "response.in_progress", json!({"response":created_obj}));
    if let Some(items) = response_obj.get("output").and_then(|o| o.as_array()) {
        for (idx, item) in items.iter().enumerate() {
            ev(&mut payload, "response.output_item.added", json!({"output_index":idx,"item":item}));
            match item.get("type").and_then(|t| t.as_str()) {
                Some("message") => {
                    let text = item.pointer("/content/0/text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                    ev(&mut payload, "response.content_part.added", json!({"item_id":item["id"],"output_index":idx,
                        "content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}));
                    // Delta per potongan kata supaya klien melihat streaming.
                    let mut rest = text.as_str();
                    while !rest.is_empty() {
                        let cut = rest.char_indices().nth(24).map(|(i, _)| i).unwrap_or(rest.len());
                        let (chunk, tail) = rest.split_at(cut);
                        ev(&mut payload, "response.output_text.delta", json!({"item_id":item["id"],
                            "output_index":idx,"content_index":0,"delta":chunk}));
                        rest = tail;
                    }
                    ev(&mut payload, "response.output_text.done", json!({"item_id":item["id"],
                        "output_index":idx,"content_index":0,"text":text}));
                    ev(&mut payload, "response.content_part.done", json!({"item_id":item["id"],
                        "output_index":idx,"content_index":0,
                        "part":{"type":"output_text","text":text,"annotations":[]}}));
                }
                Some("function_call") => {
                    let args = item.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}").to_string();
                    ev(&mut payload, "response.function_call_arguments.delta", json!({"item_id":item["id"],
                        "output_index":idx,"delta":args}));
                    ev(&mut payload, "response.function_call_arguments.done", json!({"item_id":item["id"],
                        "output_index":idx,"arguments":args}));
                }
                _ => {}
            }
            ev(&mut payload, "response.output_item.done", json!({"output_index":idx,"item":item}));
        }
    }
    ev(&mut payload, "response.completed", json!({"response":response_obj}));
    Response::builder().status(200)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(payload)).unwrap()
}

async fn messages(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = validate_generation_params(&body) { return r; }
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    let est = estimate_tokens(&body);
    let (gw, reservation) = match gateway_auth_reserve(&st, &headers, Some(&model), est) {
        Ok(v) => v, Err(r) => return r };
    let want_stream = body.get("stream").and_then(|s| s.as_bool()).unwrap_or(false);
    let mut openai = translate::anthropic_req_to_openai(&body);
    openai["stream"] = json!(false);
    let resp = GATEWAY_RESERVATION.scope(reservation,
        GATEWAY_KEY_ID.scope(gw, run_chat(&st, openai))).await;
    release_gateway_reservation(&st, gw, reservation);
    if resp.status() != StatusCode::OK { return resp; }
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024).await.unwrap_or_default();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    let anthropic = translate::openai_resp_to_anthropic(&parsed, &model);
    if want_stream {
        let text = anthropic.pointer("/content/0/text").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let payload = format!(
            "event: message_start\ndata: {}\n\nevent: content_block_start\ndata: {}\n\nevent: content_block_delta\ndata: {}\n\nevent: content_block_stop\ndata: {}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
            json!({"type":"message_start","message":anthropic}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":anthropic.pointer("/usage/output_tokens").cloned().unwrap_or(json!(0))}}),
            json!({"type":"message_stop"}));
        return Response::builder().status(200).header(header::CONTENT_TYPE, "text/event-stream")
            .body(Body::from(payload)).unwrap();
    }
    (StatusCode::OK, Json(anthropic)).into_response()
}

fn target_catalog_ok(st: &Shared, target: &Target) -> bool {
    let Some(cid) = target.provider_id.strip_prefix("custom:")
        .and_then(|v| v.parse::<i64>().ok()) else { return false };
    list_custom(st).iter().find(|c| c.id == cid)
        .map(|cp| cp.enabled
            && (cp.models.is_empty() || cp.models.iter().any(|m| m == &target.model)))
        .unwrap_or(false)
}
fn check_model(st: &Shared, model: &str) -> Option<Response> {
    let not_found = |msg: String| -> Response {
        (StatusCode::NOT_FOUND, Json(json!({"error":{"message":msg,"type":"invalid_request_error","code":"model_not_found"}}))).into_response()
    };
    if model.trim().is_empty() {
        return Some((StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":"model wajib diisi","type":"invalid_request_error","code":"model_required"}}))).into_response());
    }
    if find_combo(&list_combos(st), model).is_some() { return None; }
    if let Some((prefix, rest)) = model.split_once('/') {
        if prefix.trim().is_empty() || rest.trim().is_empty() {
            return Some((StatusCode::BAD_REQUEST, Json(json!({"error":{
                "message":"model harus format prefix/model dengan model non-kosong",
                "type":"invalid_request_error","code":"model_required"}}))).into_response());
        }
    }
    let (prefix, rest) = match model.split_once('/') {
        Some((p, r)) => (p.to_string(), r.to_string()),
        None => (String::new(), model.to_string()),
    };
    if !prefix.is_empty() {
        for cp in list_custom(st) {
            if cp.prefix == prefix {
                if !cp.enabled { return Some(not_found(format!("Custom provider {} nonaktif", prefix))); }
                if cp.models.is_empty() || cp.models.iter().any(|m| m == &rest) { return None; }
                return Some(not_found(format!("Model {}/{} tidak ada di custom provider {}. Model aktif: {}",
                    prefix, rest, cp.name, cp.models.iter().map(|m| format!("{}/{}", prefix, m)).collect::<Vec<_>>().join(", "))));
            }
        }
        return Some(not_found(format!("Model {} tidak ada: prefix custom {} tidak dikenal. Lihat GET /v1/models", model, prefix)));
    }
    let known = list_custom(st).iter().any(|cp| cp.enabled
        && cp.models.iter().any(|m| m == &rest));
    if known { None } else {
        Some(not_found(format!("Model {} tidak ada. Pakai format prefix/model dari GET /v1/models", model)))
    }
}

fn pool_health_db(db: &Connection, owner: &str) -> (i64, i64, Option<i64>) {
    // Query kolom minimal saja: doctor membaca DB lama/parsial
    // yang mungkin belum punya semua kolom pool_keys. Owner
    // varian lama (custom:01) dihitung sebagai pool kanonis.
    let now = now_secs();
    let want = canonical_pool_owner(owner);
    let mut enabled = 0i64;
    let mut healthy = 0i64;
    let mut wake: Option<i64> = None;
    if let Ok(mut stmt) = db.prepare(
        "SELECT owner, enabled, cooldown_until FROM pool_keys") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?))
        }) {
            for row in rows.filter_map(|r| r.ok()) {
                if canonical_pool_owner(&row.0) != want || row.1 == 0 {
                    continue;
                }
                enabled += 1;
                if row.2 <= now {
                    healthy += 1;
                } else {
                    wake = Some(wake.map(|w: i64| w.min(row.2))
                                    .unwrap_or(row.2));
                }
            }
        }
    }
    (enabled, healthy, wake)
}
/// Model katalog jujur: provider/custom/combo yang semua key-nya
/// cooldown berstatus istirahat (bukan siap/aktif), katalog vs
/// passthrough ditandai, model tanpa harga ditandai.
fn active_models(st: &Shared) -> Vec<Value> {
    let mut data = Vec::new();
    let mut state_by_id: HashMap<String, String> = HashMap::new();
    let customs = list_custom(st);
    let combos = list_combos(st);
    // Kesehatan pool semua owner sekali jalan.
    let mut health: HashMap<String, (i64, i64, Option<i64>)> = HashMap::new();
    let price_map;
    {
        let db = lock_db(&st);
        price_map = pricing_map(&db);
        for cp in &customs {
            let owner = format!("custom:{}", cp.id);
            health.insert(owner.clone(), pool_health_db(&db, &owner));
        }
    }
    for cp in &customs {
        if !cp.enabled { continue; }
        let owner = format!("custom:{}", cp.id);
        let (enabled_keys, healthy_keys, wake) = health.get(&owner).copied().unwrap_or((0, 0, None));
        let total_keys: i64 = {
            let db = lock_db(&st);
            db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
                params![owner], |r| r.get(0)).unwrap_or(0)
        };
        // Tanpa key sama sekali custom jalan tanpa auth (dummy pool).
        let status = if total_keys == 0 || healthy_keys > 0 { "aktif" }
            else if enabled_keys > 0 { "istirahat" } else { "nonaktif" };
        for m in &cp.models {
            let id = format!("{}/{}", cp.prefix, m);
            if state_by_id.contains_key(&id) { continue; }
            state_by_id.insert(id.clone(), status.to_string());
            let known = pricing_known(&price_map, &owner, m);
            data.push(json!({"id":id,"object":"model","owned_by":cp.name,"provider":cp.name,
                "prefix":cp.prefix,"model":m,"source":"custom","status":status,
                "catalog":true,"passthrough":cp.models.is_empty(),
                "pricing_known":known,
                "pricing_status":if known { "diketahui" } else { "tanpa_harga" },
                "enabled_keys":enabled_keys,"healthy_keys":healthy_keys,
                "wake_at":if status == "istirahat" { json!(wake) } else { Value::Null }}));
        }
    }
    // Keadaan member combo, termasuk member passthrough di luar katalog.
    fn member_state(st: &Shared, combos: &[Combo], state_by_id: &HashMap<String, String>,
                    health: &HashMap<String, (i64, i64, Option<i64>)>,
                    customs: &[CustomProvider], member: &str, seen: &mut Vec<String>) -> Option<String> {
        if let Some(s) = state_by_id.get(member) { return Some(s.clone()); }
        if let Some(combo) = find_combo(&combos, member) {
            if seen.iter().any(|n| combo_name_eq(n, member)) { return None; }
            seen.push(member.to_string());
            let mut resting = false;
            let mut nonaktif = false;
            for m in &combo.members {
                match member_state(st, combos, state_by_id, health, customs, m, seen).as_deref() {
                    Some("aktif") => { seen.pop(); return Some("aktif".into()); }
                    Some("istirahat") => resting = true,
                    Some("nonaktif") => nonaktif = true,
                    _ => {}
                }
            }
            seen.pop();
            return if resting { Some("istirahat".into()) }
                else if nonaktif { Some("nonaktif".into()) } else { None };
        }
        // Member legacy telanjang: nilai keadaan leaf kanonisnya.
        let canonical;
        let member = if member.contains('/') { member } else {
            canonical = canonical_bare_leaf(st, member)?;
            if let Some(s) = state_by_id.get(&canonical) {
                return Some(s.clone());
            }
            &canonical
        };
        let (prefix, model) = member.split_once('/')?;
        if model.trim().is_empty() { return None; }
        if let Some(cp) = customs.iter().find(|c| c.prefix == prefix) {
            if !cp.enabled { return None; }
            if !cp.models.is_empty() && !cp.models.iter().any(|m| m == model) {
                return None;
            }
            let owner = format!("custom:{}", cp.id);
            let (enabled, healthy, _) = health.get(&owner).copied().unwrap_or((0, 0, None));
            if healthy > 0 { return Some("aktif".into()); }
            if enabled > 0 { return Some("istirahat".into()); }
            // Custom tanpa key jalan tanpa auth; key semua nonaktif tidak.
            let db = lock_db(&st);
            let total: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
                params![owner], |r| r.get(0)).unwrap_or(0);
            return if total == 0 { Some("aktif".into()) } else { Some("nonaktif".into()) };
        }
        None
    }
    for c in &combos {
        if state_by_id.contains_key(&c.name) { continue; }
        let mut status: Option<String> = None;
        for m in &c.members {
            match member_state(st, &combos, &state_by_id, &health, &customs, m, &mut Vec::new()).as_deref() {
                Some("aktif") => { status = Some("aktif".into()); break; }
                Some("istirahat") => status = Some("istirahat".into()),
                Some("nonaktif") if status.is_none() => status = Some("nonaktif".into()),
                _ => {}
            }
        }
        let Some(status) = status else { continue };
        state_by_id.insert(c.name.clone(), status.clone());
        let members: Vec<String> = c.members.iter()
            .map(|m| canonical_bare_leaf(st, m).unwrap_or_else(|| m.clone()))
            .collect();
        data.push(json!({"id":c.name,"object":"model","owned_by":"combo","provider":"Combo",
            "prefix":"","model":c.name,"source":"combo","status":status,"members":members,
            "catalog":true,"passthrough":false,"pricing_known":false,
            "pricing_status":"tergantung_anggota"}));
    }
    data
}
/// Custom passthrough: prefix yang model di luar daftarnya boleh
/// diteruskan, ditandai terpisah dari katalog model.
fn passthrough_providers(st: &Shared) -> Vec<Value> {
    let mut out = Vec::new();
    for cp in list_custom(st) {
        if cp.enabled && cp.models.is_empty() {
            let owner = format!("custom:{}", cp.id);
            let (enabled, healthy, wake, total) = {
                let db = lock_db(&st);
                let (e, h, w) = pool_health_db(&db, &owner);
                let total: i64 = db.query_row(
                    "SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
                    params![owner], |r| r.get(0)).unwrap_or(0);
                (e, h, w, total)
            };
            // Custom tanpa key jalan tanpa auth.
            let status = if total == 0 || healthy > 0 { "aktif" }
                else if enabled > 0 { "istirahat" } else { "nonaktif" };
            out.push(json!({"prefix":cp.prefix,"provider":cp.name,"source":"custom",
                "catalog":false,"passthrough":true,"status":status,
                "has_key":total > 0,
                "enabled_keys":enabled,"healthy_keys":healthy,
                "total_keys":total,
                "wake_at":if status == "istirahat" { json!(wake) } else { Value::Null }}));
        }
    }
    out
}
/// Entri model passthrough untuk GET /v1/models/{id}: model di luar
/// daftar yang chat-nya memang diteruskan (custom API key
/// passthrough berkey, custom tanpa daftar model) bisa diambil
/// konsisten, bukan 404 padahal chat jalan. Model yang chat-nya
/// ditolak (katalog tertutup, custom berdaftar, belum ada key)
/// tetap None -> 404.
fn passthrough_model_entry(st: &Shared, id: &str) -> Option<Value> {
    let (prefix, model) = id.split_once('/')?;
    if prefix.trim().is_empty() || model.trim().is_empty() { return None; }
    for cp in list_custom(st) {
        if cp.prefix == prefix {
            if !cp.enabled || !cp.models.is_empty() { return None; }
            let owner = format!("custom:{}", cp.id);
            let (enabled, healthy, wake, total, known) = {
                let db = lock_db(&st);
                let (e, h, w) = pool_health_db(&db, &owner);
                let total: i64 = db.query_row(
                    "SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
                    params![owner], |r| r.get(0)).unwrap_or(0);
                let known = pricing_known(&pricing_map(&db), &owner, model);
                (e, h, w, total, known)
            };
            let status = if total == 0 || healthy > 0 { "aktif" }
                else if enabled > 0 { "istirahat" } else { "nonaktif" };
            return Some(json!({"id":id,"object":"model","owned_by":cp.name,
                "provider":cp.name,"prefix":cp.prefix,"model":model,
                "source":"custom","status":status,
                "catalog":false,"passthrough":true,
                "pricing_known":known,
                "pricing_status":if known { "diketahui" } else { "tanpa_harga" },
                "enabled_keys":enabled,"healthy_keys":healthy,
                "total_keys":total,
                "wake_at":if status == "istirahat" { json!(wake) } else { Value::Null }}));
        }
    }
    None
}
fn filter_passthrough_for_gateway(st: &Shared, gw: i64,
                                  list: Vec<Value>) -> Vec<Value> {
    let Some((am, ap)) = gateway_restrictions(st, gw) else { return list };
    if am.is_empty() && ap.is_empty() { return list; }
    list.into_iter().filter(|entry| {
        let prefix = entry.get("prefix").and_then(|p| p.as_str())
            .unwrap_or("");
        let leaf = format!("{}/", prefix);
        let provider_ok = ap.is_empty() || provider_allowed(st, &ap, &leaf);
        let model_ok = am.is_empty() || am.iter().any(|m|
            allowed_entry_touches_provider(st, m, &leaf));
        provider_ok && model_ok
    }).collect()
}

async fn list_models(State(st): State<Shared>, headers: HeaderMap) -> Response {
    let gw = match gateway_auth(&st, &headers, None) { Ok(g) => g, Err(r) => return r };
    let data = filter_models_for_gateway(&st, gw, active_models(&st));
    // Custom tanpa daftar model passthrough tampil
    // eksplisit di sini juga, bukan hanya di /api/models dashboard.
    let passthrough = filter_passthrough_for_gateway(
        &st, gw, passthrough_providers(&st));
    (StatusCode::OK, Json(json!({"object":"list","data":data,
        "passthrough_providers":passthrough}))).into_response()
}

async fn get_model(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<String>) -> Response {
    let gw = match gateway_auth(&st, &headers, Some(&id)) { Ok(g) => g, Err(r) => return r };
    let data = filter_models_for_gateway(&st, gw, active_models(&st));
    if let Some(m) = data.iter()
        .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(id.as_str())) {
        return (StatusCode::OK, Json(m.clone())).into_response();
    }
    // Model telanjang yang chat-nya jalan (custom) bisa
    // diambil juga, mengembalikan entri kanonis prefix/model.
    if !id.contains('/') {
        if let Some(m) = data.iter().find(|m|
            m.get("model").and_then(|i| i.as_str()) == Some(id.as_str())
            && m.get("source").and_then(|i| i.as_str()) == Some("provider")) {
            return (StatusCode::OK, Json(m.clone())).into_response();
        }
    }
    // Passthrough/custom tanpa katalog yang bisa chat: konsisten 200.
    if let Some(m) = passthrough_model_entry(&st, &id) {
        return (StatusCode::OK, Json(m)).into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"error":{"message":format!("Model {} tidak ada atau belum aktif. Isi API key providernya atau pilih dari GET /v1/models", id),
        "type":"invalid_request_error","code":"model_not_found"}}))).into_response()
}

async fn api_models(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let data = active_models(&st);
    (StatusCode::OK, Json(json!({"total":data.len(),"data":data,
        "passthrough_providers":passthrough_providers(&st)}))).into_response()
}

/// Model efektif media: dari model, atau provider + model pertama provider itu.
/// Auth gateway selalu memakai model efektif ini, tidak bisa bypass dengan
/// mengosongkan model.
fn media_effective_model(st: &Shared, body: &Value) -> String {
    media_effective_model_for(st, body, "")
}
/// Provider saja (tanpa model) hanya untuk search dan voices:
/// di-expand ke prefix/model-pertama supaya auth gateway dan
/// restriksi allowed_models/allowed_providers dinilai persis
/// seperti request prefix/model biasa, bukan leaf "prefix" telanjang
/// yang lolos/gagal tidak konsisten. Provider boleh ditulis
/// prefix, id bawaan, prefix custom, atau custom:id.
fn media_effective_model_for(st: &Shared, body: &Value, path: &str) -> String {
    let provider_only = |raw: &str| -> Option<String> {
        let raw = raw.trim();
        if raw.is_empty() || raw.contains('/') { return None; }
        if find_combo(&list_combos(st), raw).is_some() {
            return Some(raw.to_string());
        }
        for cp in list_custom(st) {
            if cp.prefix == raw || raw == format!("custom:{}", cp.id) {
                return Some(match cp.models.first() {
                    Some(m) => format!("{}/{}", cp.prefix, m),
                    None => format!("{}/", cp.prefix),
                });
            }
        }
        None
    };
    if let Some(m) = body.get("model").and_then(|m| m.as_str()).filter(|m| !m.trim().is_empty()) {
        let m = m.trim().to_string();
        if matches!(path, "search" | "audio/voices") {
            // "prefix/*" sama dengan provider saja untuk
            // voices/search, bukan model bernama "*".
            let bare = m.strip_suffix("/*").unwrap_or(&m);
            if let Some(expanded) = provider_only(bare) { return expanded; }
        }
        return m;
    }
    let provider = body.get("provider").and_then(|m| m.as_str()).unwrap_or("").trim().to_string();
    if provider.is_empty() { return String::new(); }
    if matches!(path, "search" | "audio/voices") {
        if let Some(bare) = provider.strip_suffix("/*") {
            if let Some(expanded) = provider_only(bare) { return expanded; }
        }
    }
    if provider.contains('/') { return provider; }
    if let Some(expanded) = provider_only(&provider) { return expanded; }
    format!("{}/", provider)
}
fn media_leaf_target(st: &Shared, model: &str) -> Vec<Target> {
    expand_single(st, model)
}
/// Target media termasuk member combo, terfilter restriksi gateway
/// per target seperti chat.
fn media_targets(st: &Shared, model: &str,
                 restrictions: Option<&(Vec<String>, Vec<String>)>) -> Vec<Target> {
    media_targets_mut(st, model, restrictions, true)
}
/// Ekspansi media untuk reservasi USD: target sama persis
/// eksekusi media (termasuk custom media dan member
/// combo media), tanpa efek samping round-robin/random.
fn media_targets_pricing(st: &Shared, model: &str,
                 restrictions: Option<&(Vec<String>, Vec<String>)>) -> Vec<Target> {
    media_targets_mut(st, model, restrictions, false)
}
fn media_targets_mut(st: &Shared, model: &str,
                 restrictions: Option<&(Vec<String>, Vec<String>)>,
                 mutate: bool) -> Vec<Target> {
    fn inner(st: &Shared, model: &str, seen: &mut Vec<String>,
             restrictions: Option<&(Vec<String>, Vec<String>)>,
             combo_named: bool, mutate: bool) -> Vec<Target> {
        let combos = list_combos(st);
        if let Some(combo) = find_combo(&combos, model) {
            if seen.iter().any(|n| combo_name_eq(n, model)) { return Vec::new(); }
            seen.push(model.to_string());
            let named = combo_named || restrictions
                .map(|(am, _)| model_entry_allowed_st(st, am, model)).unwrap_or(false);
            let mut members = combo.members.clone();
            if mutate && members.len() > 1 && combo.strategy == "round_robin" {
                let mut c = lock(&st.rr_counter); *c += 1;
                let n = members.len(); members.rotate_left((*c as usize) % n);
            } else if mutate && members.len() > 1 && combo.strategy == "random" {
                shuffle_members(&mut members, random_seed());
            }
            let mut out = Vec::new();
            for m in &members { out.extend(inner(st, m, seen, restrictions, named, mutate)); }
            seen.pop();
            return out;
        }
        let targets = media_leaf_target(st, model);
        match restrictions {
            None => targets,
            Some((am, ap)) => targets.into_iter().filter(|t| {
                let leaf = format!("{}/{}", t.prefix, t.model);
                (combo_named || am.is_empty() || model_entry_allowed_st(st, am, &leaf)
                    || model_entry_allowed_st(st, am, model))
                    && (ap.is_empty() || provider_allowed(st, ap, &leaf))
            }).collect(),
        }
    }
    inner(st, model, &mut Vec::new(), restrictions, false, mutate)
}
fn media_unsupported_reason(target: &Target, path: &str) -> Option<String> {
    if target.format == "gemini" && path != "embeddings" {
        return Some(format!("Media {} selain embeddings butuh adapter khusus, kredensial tidak dikirim", target.display));
    }
    None
}
fn media_url(target: &Target, path: &str) -> String {
    let raw = target.base_url.trim().trim_end_matches('/');
    // Query base (mis. api-version) tidak ikut ke endpoint media turunan.
    let base = raw.split('?').next().unwrap_or(raw).trim_end_matches('/');
    if target.exact_media_url { return base.to_string(); }
    if base.ends_with(&format!("/{}", path)) { return base.to_string(); }
    // Base chat diturunkan ke endpoint media sejajar:
    // .../v1/chat/completions -> .../v1/embeddings, dst.
    for suffix in ["/chat/completions", "/responses", "/messages"] {
        if let Some(b) = base.strip_suffix(suffix) {
            return format!("{}/{}", b.trim_end_matches('/'), path);
        }
    }
    if let Some(b) = base.strip_suffix("/v1beta/models") {
        return format!("{}/v1/{}", b.trim_end_matches('/'), path);
    }
    if base.ends_with("/v1") {
        return format!("{}/{}", base, path);
    }
    if let Some(pos) = base.rfind("/v1/") {
        return format!("{}/v1/{}", &base[..pos], path);
    }
    format!("{}/v1/{}", base, path)
}
/// Durasi detik mentah (tanpa clamp) dari nilai angka/string
/// field detik: "10", "10s", "2m", "1h", "60000ms", "1:30",
/// "01:02:03". Suffix satuan ditafsirkan benar, bukan dibuang
/// ("60000ms" = 60 detik, bukan 60000 detik); string rusak,
/// negatif, komponen menit/detik >=60, dan eksponen = None.
fn duration_raw_seconds(v: &Value) -> Option<f64> {
    parse_duration_raw(v, false)
}
/// Durasi detik mentah dari field milidetik (duration_ms/
/// durationMs): angka/string tanpa suffix = milidetik, suffix
/// satuan eksplisit ("60s", "2m") ditafsirkan apa adanya.
fn duration_ms_raw_seconds(v: &Value) -> Option<f64> {
    parse_duration_raw(v, true)
}
fn parse_duration_raw(v: &Value, field_is_ms: bool) -> Option<f64> {
    fn plain_number(t: &str) -> Option<f64> {
        let t = t.trim();
        if t.is_empty()
            || !t.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            || t.matches('.').count() > 1 {
            return None;
        }
        t.parse::<f64>().ok().filter(|x| x.is_finite())
    }
    let secs = match v {
        Value::Number(n) => {
            let x = n.as_f64()?;
            if field_is_ms { x / 1000.0 } else { x }
        }
        Value::String(t) => {
            let t = t.trim().to_ascii_lowercase();
            if t.contains(':') {
                if field_is_ms { return None; }
                let parts: Vec<&str> = t.split(':').collect();
                if !(2..=3).contains(&parts.len()) { return None; }
                let mut total = 0.0f64;
                for (i, part) in parts.iter().enumerate() {
                    let x = plain_number(part)?;
                    // Komponen sesudah yang pertama wajib <60.
                    if i > 0 && x >= 60.0 { return None; }
                    total = total * 60.0 + x;
                }
                total
            } else {
                // Suffix satuan terpanjang dulu.
                let (num, factor) = [
                    ("milliseconds", 0.001), ("millisecond", 0.001),
                    ("seconds", 1.0), ("second", 1.0),
                    ("minutes", 60.0), ("minute", 60.0),
                    ("hours", 3600.0), ("hour", 3600.0),
                    ("msecs", 0.001), ("msec", 0.001), ("ms", 0.001),
                    ("secs", 1.0), ("sec", 1.0),
                    ("mins", 60.0), ("min", 60.0),
                    ("hrs", 3600.0), ("hr", 3600.0),
                    ("s", 1.0), ("m", 60.0), ("h", 3600.0),
                ].iter().find_map(|(suffix, factor)| {
                    t.strip_suffix(suffix)
                        .map(|num| (num.trim().to_string(), *factor))
                }).unwrap_or_else(|| {
                    (t.clone(), if field_is_ms { 0.001 } else { 1.0 })
                });
                plain_number(&num)? * factor
            }
        }
        _ => return None,
    };
    if secs.is_finite() && secs > 0.0 { Some(secs) } else { None }
}
/// Durasi detik untuk estimasi/floor respons: clamp 24 jam.
fn duration_seconds_value(v: &Value) -> Option<f64> {
    duration_raw_seconds(v).map(|secs| secs.min(86_400.0))
}
fn duration_ms_seconds_value(v: &Value) -> Option<f64> {
    duration_ms_raw_seconds(v)
        .filter(|secs| *secs <= 86_400.0)
}
/// Petunjuk durasi media di body request/respons (video,
/// transkripsi verbose, TTS): semua alias detik/milidetik
/// snake_case dan camelCase di semua parent (atas/input/
/// parameters/config/usage). Petunjuk terbesar yang menang:
/// duration kecil tidak menutupi durationMs besar.
fn media_duration_seconds(body: &Value) -> Option<f64> {
    let mut best: Option<f64> = None;
    let mut consider = |secs: Option<f64>| {
        if let Some(secs) = secs {
            let secs = secs.min(86_400.0);
            best = Some(best.map(|b: f64| b.max(secs)).unwrap_or(secs));
        }
    };
    for parent in MULTIPLIER_PARENTS.iter().chain(["usage"].iter()) {
        for field in DURATION_SECONDS_FIELDS {
            consider(nested_field(body, parent, field)
                .and_then(duration_seconds_value));
        }
        for field in DURATION_MS_FIELDS {
            consider(nested_field(body, parent, field)
                .and_then(duration_ms_seconds_value));
        }
    }
    best
}
/// Token-ekuivalen per detik media: durasi panjang tidak lagi
/// diestimasi sama dengan klip pendek (8192 datar).
const MEDIA_TOKENS_PER_SECOND: f64 = 128.0;
fn duration_token_estimate(secs: f64, multiplier: i64) -> i64 {
    (secs * MEDIA_TOKENS_PER_SECOND).ceil() as i64
        * multiplier.max(1)
}
/// Estimasi media jujur: 8192 per hasil (n/best_of/alias pengali
/// dan num_images/num_outputs/num_videos dikalikan), body besar,
/// dan durasi yang dinyatakan klien (termasuk duration_ms) mana
/// terbesar.
fn media_estimate_tokens(body: &Value) -> i64 {
    let n = media_multiplier(body);
    let mut est = 8192i64.saturating_mul(n)
        .max((body.to_string().len() as i64 / 4).max(1));
    if let Some(secs) = media_duration_seconds(body) {
        est = est.max(duration_token_estimate(secs, n));
    }
    est
}
/// Estimasi transkripsi multipart: ukuran file menentukan durasi
/// kasar (audio ~16 KB/detik pada 128 kbps), bukan 8192 datar
/// untuk file sebesar apa pun. Petunjuk durasi form menang bila
/// lebih besar.
fn transcription_estimate_tokens(payload_len: usize,
                                 duration_hint: Option<f64>) -> i64 {
    let by_size = (payload_len as i64 / 125).max(8192);
    match duration_hint {
        Some(secs) => by_size.max(duration_token_estimate(secs, 1)),
        None => by_size,
    }
}

/// Adapter Gemini embeddings: OpenAI {input} ->
/// POST /v1beta/models/{model}:embedContent (satu) atau
/// :batchEmbedContents (banyak), auth x-goog-api-key.
/// Input array token (angka) ditolak sebelum kredensial dikirim.
fn gemini_embedding_request(target: &Target, body: &Value)
    -> Result<(String, Value), String> {
    let inputs: Vec<String> = match body.get("input") {
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(Value::Array(a)) if !a.is_empty()
            && a.iter().all(|v| v.as_str().map(|s| !s.is_empty()).unwrap_or(false)) => {
            a.iter().map(|v| v.as_str().unwrap().to_string()).collect()
        }
        _ => return Err(
            "input embeddings Gemini wajib string atau array string non-kosong".into()),
    };
    let base = target.base_url.trim().trim_end_matches('/');
    let models_base = if base.ends_with("/models") { base.to_string() }
        else if base.ends_with("/v1beta") || base.ends_with("/v1") {
            format!("{}/models", base)
        } else if base.contains("generativelanguage") {
            format!("{}/v1beta/models", base)
        } else { format!("{}/models", base) };
    let model = target.model.trim().trim_start_matches("models/");
    let mut extra = json!({});
    if let Some(dim) = body.get("dimensions").and_then(|v| v.as_i64()) {
        if dim > 0 { extra["outputDimensionality"] = json!(dim); }
    }
    if inputs.len() == 1 {
        let mut req = json!({"content":{"parts":[{"text":inputs[0]}]}});
        if let Some(dim) = extra.get("outputDimensionality") {
            req["outputDimensionality"] = dim.clone();
        }
        Ok((format!("{}/{}:embedContent", models_base, encode_segment(model)), req))
    } else {
        let requests: Vec<Value> = inputs.iter().map(|text| {
            let mut r = json!({"model":format!("models/{}", model),
                "content":{"parts":[{"text":text}]}});
            if let Some(dim) = extra.get("outputDimensionality") {
                r["outputDimensionality"] = dim.clone();
            }
            r
        }).collect();
        Ok((format!("{}/{}:batchEmbedContents", models_base,
                     encode_segment(model)),
            json!({"requests":requests})))
    }
}
/// Respons Gemini {embedding:{values}} / {embeddings:[{values}]}
/// -> bentuk OpenAI embeddings.
fn gemini_embedding_response(parsed: &Value, model: &str) -> Option<Value> {
    let values: Vec<Value> = if let Some(v) = parsed.pointer("/embedding/values") {
        vec![v.clone()]
    } else if let Some(arr) = parsed.get("embeddings").and_then(|e| e.as_array()) {
        arr.iter().filter_map(|e| e.get("values").cloned()).collect()
    } else { return None; };
    if values.is_empty() { return None; }
    let data: Vec<Value> = values.into_iter().enumerate().map(|(i, v)| {
        json!({"object":"embedding","index":i,"embedding":v})
    }).collect();
    Some(json!({"object":"list","data":data,"model":model,
        "usage":{"prompt_tokens":0,"total_tokens":0}}))
}
/// Search/voices provider saja adalah operasi provider, bukan
/// pemakaian model pertama provider itu. Restriksi dinilai jujur:
/// allowed_providers harus mengizinkan providernya, dan
/// allowed_models (bila diisi) harus wildcard provider itu
/// ("prefix/*" atau "*"); izin satu model spesifik tidak
/// mengizinkan operasi providernya.
fn media_provider_operation(st: &Shared, body: &Value, path: &str) -> bool {
    if !matches!(path, "search" | "audio/voices") { return false; }
    let raw = body.get("model").and_then(|m| m.as_str())
        .filter(|m| !m.trim().is_empty())
        .or_else(|| body.get("provider").and_then(|m| m.as_str()))
        .unwrap_or("").trim();
    let bare = raw.strip_suffix("/*").unwrap_or(raw);
    !bare.is_empty() && !bare.contains('/')
        && find_combo(&list_combos(st), bare).is_none()
}
fn provider_operation_allowed(st: &Shared, gw: i64, model: &str) -> bool {
    if gw <= 0 { return true; }
    let Some((am, ap)) = gateway_restrictions(st, gw) else { return true };
    let provider_ok = ap.is_empty() || provider_allowed(st, &ap, model);
    // Wildcard yang mencakup SEMUA model provider ini: "*",
    // "prefix/*", "id/*", "custom:id/*", "prefix*", "pref*"
    // lolos; "prefix/m*" (sebagian model) dan model spesifik
    // tidak mengizinkan operasi provider.
    let model_ok = am.is_empty() || am.iter().any(|entry|
        allowed_entry_covers_provider(st, entry, model));
    provider_ok && model_ok
}

/// Proxy generik media/search: embeddings, images, audio, search.
/// Lewat pool yang sama, coba key berikutnya lalu target combo berikutnya.
async fn media_proxy(st: &Shared, headers: &HeaderMap, body: Value, path: &str) -> Response {
    if let Err(r) = validate_generation_params(&body) { return r; }
    let model = media_effective_model_for(st, &body, path);
    // Estimasi media: 8192 per hasil (n/best_of dikalikan), body
    // besar, dan durasi dinyatakan klien mana yang terbesar.
    let est = media_estimate_tokens(&body);
    let provider_op = media_provider_operation(st, &body, path);
    let (gw, reservation) = if provider_op {
        let gw0 = match gateway_auth(st, headers, None) {
            Ok(g) => g, Err(r) => return r };
        if !provider_operation_allowed(st, gw0, &model) {
            return (StatusCode::FORBIDDEN, Json(json!({"error":{
                "message":format!("Operasi provider {} tidak diizinkan untuk key gateway ini (search/voices provider saja butuh izin provider atau wildcard model provider itu)", model.split('/').next().unwrap_or("")),
                "type":"gateway_key_error","code":"model_not_allowed"}}))).into_response();
        }
        match gateway_auth_reserve_provider_op(st, headers, &model, est, path) {
            Ok(v) => v, Err(r) => return r }
    } else {
        match gateway_auth_reserve_media(st, headers, &model, est, path) {
            Ok(v) => v, Err(r) => return r }
    };
    let floor = reservation.0.max(est);
    let resp = media_proxy_inner(st, body, path, &model, gw,
        provider_op, floor).await;
    release_gateway_reservation(st, gw, reservation);
    resp
}
async fn media_proxy_inner(st: &Shared, body: Value, path: &str, model: &str, gw: i64, provider_op: bool, usage_floor: i64) -> Response {
    if encryption_locked(st) { return locked_response(); }
    // Model media wajib non-kosong (search/voices boleh provider
    // saja, sudah di-expand ke prefix/model-pertama; provider tanpa
    // model katalog tetap jalan sebagai prefix/ untuk voices/search).
    let model_part = model.split_once('/').map(|(_, r)| r.trim()).unwrap_or("");
    if model.trim().is_empty() || (!matches!(path, "search" | "audio/voices")
        && model_part.is_empty()
        && find_combo(&list_combos(st), model).is_none()) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":"model media wajib diisi format prefix/model","type":"invalid_request_error",
            "code":"model_required"}}))).into_response();
    }
    // Operasi provider: allowed_models sudah dinilai sebagai
    // wildcard provider di media_proxy; saringan target hanya
    // memakai allowed_providers supaya model pertama yang
    // kebetulan tidak cocok izin spesifik tidak membuang target.
    let restrictions = gateway_restrictions(st, gw)
        .map(|(am, ap)| if provider_op { (Vec::new(), ap) } else { (am, ap) })
        .filter(|(am, ap)| !am.is_empty() || !ap.is_empty());
    let targets = media_targets(st, model, restrictions.as_ref());
    if targets.is_empty() {
        log_console(st, "", model, 404, "media: provider tidak ditemukan/terlarang");
        return (StatusCode::NOT_FOUND, Json(json!({"error":{"message":format!("Provider tidak ditemukan untuk model {}", model)}}))).into_response();
    }
    let deadline = Instant::now() + std::time::Duration::from_secs(240);
    let mut attempts = 0usize;
    let mut last: Option<Response> = None;
    'targets: for target in &targets {
        if target.model.trim().is_empty() && !matches!(path, "search" | "audio/voices") {
            last = Some((StatusCode::BAD_REQUEST, Json(json!({"error":{
                "message":"model media wajib non-kosong","code":"model_required"}}))).into_response());
            continue;
        }
        if let Some(reason) = media_unsupported_reason(target, path) {
            log_console(st, &target.provider_id, &target.model, 501, "media: provider/endpoint tidak didukung");
            last = Some((StatusCode::NOT_IMPLEMENTED, Json(json!({"error":{
                "message":reason,"type":"not_supported","code":"media_not_supported",
                "provider":target.provider_id}}))).into_response());
            continue;
        }
        if let Err(e) = validate_base_url(&target.base_url) {
            last = Some((StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":format!("base_url tidak valid: {}", e)}}))).into_response());
            continue;
        }
        // Validasi input adapter sebelum pool/kredensial disentuh.
        let adapter_error: Option<String> =
            if target.format == "gemini" && path == "embeddings" {
                gemini_embedding_request(target, &body).err()
            } else { None };
        if let Some(e) = adapter_error {
            last = Some((StatusCode::BAD_REQUEST, Json(json!({"error":{
                "message":e,"type":"invalid_request_error",
                "code":"adapter_input_required","provider":target.provider_id}}))).into_response());
            continue;
        }
        let pick = pick_pool(st, target);
        if pick.keys.is_empty() {
            let (status, body_err, log_msg) = pool_empty_error(target, &pick);
            log_console(st, &target.provider_id, &target.model, status as i64, log_msg);
            last = Some((StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED),
                Json(body_err)).into_response());
            continue;
        }
        let url = media_url(target, path);
        for key in &pick.keys {
            if Instant::now() >= deadline || attempts >= 32 { break 'targets; }
            if !reserve_pool_key(st, key) { continue; }
            attempts += 1;
            let mut b = body.clone();
            // Alias batas output tidak diteruskan mentah ke media.
            normalize_output_limit_inner(&mut b, false);
            b["model"] = json!(target.model);
            if let Some(obj) = b.as_object_mut() { obj.remove("provider"); }
            let started = Instant::now();
            let permit = match st.upstream_sem.clone().acquire_owned().await {
                Ok(p) => p, Err(_) => break 'targets };
            let remaining = deadline.saturating_duration_since(Instant::now());
            let req = if target.format == "gemini" && path == "embeddings" {
                // Adapter embedContent/batchEmbedContents; input
                // sudah divalidasi sebelum pool diambil.
                let (gurl, gbody) = gemini_embedding_request(target, &body)
                    .unwrap_or_else(|_| (url.clone(), json!({})));
                apply_auth(st, st.client.post(&gurl), target, &key.api_key).json(&gbody)
            } else if path == "audio/voices" {
                apply_auth(st, st.client.get(&url), target, &key.api_key)
            } else {
                apply_auth(st, st.client.post(&url), target, &key.api_key).json(&b)
            };
            match req.timeout(remaining.min(std::time::Duration::from_secs(180))).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after = parse_retry_after(
                        resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), status.as_u16());
                    let ctype = resp.headers().get(header::CONTENT_TYPE).cloned();
                    let bytes = match read_body_limited(resp, 32 * 1024 * 1024).await {
                        Ok(b) => b,
                        Err(e) => {
                            record_result_gw(st, target, key, 502, started.elapsed().as_millis() as i64, 0, 0, None, gw);
                            last = Some((StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":e}}))).into_response());
                            continue;
                        }
                    };
                    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                    let reported = reported_usage_components(&parsed);
                    let (tin, tout) = if status.is_success() {
                        // Tanpa/parsial usage: floor per komponen +
                        // reservasi, termasuk durasi respons/body.
                        let mut floor = usage_floor;
                        let secs = match (media_duration_seconds(&parsed),
                                          media_duration_seconds(&body)) {
                            (Some(a), Some(b)) => Some(a.max(b)),
                            (a, b) => a.or(b),
                        };
                        if let Some(secs) = secs {
                            floor = floor.max(duration_token_estimate(
                                secs, media_multiplier(&body)));
                        }
                        reconcile_usage(reported,
                            ((b.to_string().len() as i64) / 4).max(1)
                                .saturating_mul(media_multiplier(&b)),
                            1, floor)
                    } else {
                        (reported.0.or(reported.2).unwrap_or(0),
                         reported.1.unwrap_or(0))
                    };
                    record_result_gw(st, target, key, status.as_u16(),
                        started.elapsed().as_millis() as i64, tin, tout, retry_after, gw);
                    term_log(format!("[media] provider={} key={} path={} status={}", target.provider_id, key.label, path, status.as_u16()));
                    // Adapter Gemini embeddings: ubah respons ke
                    // bentuk OpenAI; error upstream diteruskan apa adanya.
                    let out_bytes = if target.format == "gemini"
                        && path == "embeddings" && status.is_success() {
                        gemini_embedding_response(&parsed, &target.model)
                            .map(|v| v.to_string().into_bytes())
                            .unwrap_or_else(|| bytes.to_vec())
                    } else { bytes.to_vec() };
                    let mut builder = Response::builder().status(status);
                    if target.format == "gemini" && path == "embeddings"
                        && status.is_success() {
                        builder = builder.header(header::CONTENT_TYPE, "application/json");
                    } else if let Some(ct) = ctype {
                        builder = builder.header(header::CONTENT_TYPE, ct);
                    }
                    let resp_out = builder.body(Body::from(out_bytes)).unwrap();
                    if status.is_success() { return resp_out; }
                    last = Some(resp_out);
                    // 401/403/429/5xx: coba key berikutnya, lalu
                    // target/provider combo berikutnya.
                    if matches!(status.as_u16(), 401 | 403 | 429) || status.as_u16() >= 500 {
                        continue;
                    }
                    if classify(status.as_u16()) == ErrClass::Fatal { break; }
                }
                Err(e) => {
                    record_result_gw(st, target, key, 0, started.elapsed().as_millis() as i64, 0, 0, None, gw);
                    last = Some((StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":redact_secrets(&e.to_string())}}))).into_response());
                    // Gagal koneksi: key/target berikutnya.
                    continue;
                }
            }
            drop(permit);
        }
    }
    last.unwrap_or_else(|| (StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":"Semua target gagal"}}))).into_response())
}

/// Satu field multipart terparse per boundary: nama, nilai
/// teks (field file kosong), rentang byte nilai dan token nama
/// di body asli untuk penggantian presisi.
#[derive(Clone, Debug)]
struct MultipartField {
    name: String,
    value: String,
    value_range: std::ops::Range<usize>,
    name_range: std::ops::Range<usize>,
    is_file: bool,
}
/// Parse multipart/form-data per boundary dari Content-Type.
/// Field hanya dari header Content-Disposition tiap part;
/// teks name="model" di dalam isi file tidak ikut terbaca.
/// Boundary boleh dikutip, baris CRLF atau LF, parameter
/// name dikutip atau token.
fn parse_multipart_fields(body: &[u8], ctype: &str)
    -> Result<Vec<MultipartField>, String> {
    let boundary = ctype.split(';').skip(1).find_map(|param| {
        let (k, v) = param.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("boundary") {
            Some(v.trim().trim_matches('"').to_string())
        } else { None }
    }).filter(|b| !b.is_empty() && b.len() <= 70
        && !b.bytes().any(|c| matches!(c, b'\r' | b'\n')))
        .ok_or_else(|| "multipart tanpa boundary valid".to_string())?;
    let delim = format!("--{}", boundary).into_bytes();
    // Posisi delimiter sah: awal body atau sesudah LF, diikuti
    // CRLF/LF, "--" penutup, atau padding spasi/tab lalu CRLF/LF.
    let mut marks: Vec<(usize, usize, bool)> = Vec::new(); // (awal, sesudah baris, penutup)
    let mut i = 0usize;
    while i + delim.len() <= body.len() {
        if &body[i..i + delim.len()] == delim.as_slice()
            && (i == 0 || body[i - 1] == b'\n') {
            let mut j = i + delim.len();
            let closing = body[j..].starts_with(b"--");
            if closing { j += 2; }
            while j < body.len() && matches!(body[j], b' ' | b'\t') {
                j += 1;
            }
            if body[j..].starts_with(b"\r\n") {
                marks.push((i, j + 2, closing));
                i = j + 2;
                continue;
            } else if j < body.len() && body[j] == b'\n' {
                marks.push((i, j + 1, closing));
                i = j + 1;
                continue;
            } else if closing && j >= body.len() {
                marks.push((i, j, closing));
                break;
            }
        }
        i += 1;
    }
    if marks.len() < 2 {
        return Err("multipart tidak lengkap (boundary tidak ditemukan)".into());
    }
    let mut fields = Vec::new();
    for w in marks.windows(2) {
        let part_start = w[0].1;
        if w[0].2 { break; }
        // Isi part berakhir sebelum CRLF/LF pendahulu delimiter.
        let mut part_end = w[1].0;
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        if part_end < part_start { continue; }
        let part = &body[part_start..part_end];
        // Pisah header/isi pada baris kosong pertama.
        let (header_len, content_off) = match part.windows(4)
            .position(|x| x == b"\r\n\r\n") {
            Some(pos) => (pos, pos + 4),
            None => match part.windows(2).position(|x| x == b"\n\n") {
                Some(pos) => (pos, pos + 2),
                None => continue,
            },
        };
        let header = String::from_utf8_lossy(&part[..header_len])
            .into_owned();
        // Baris Content-Disposition (case-insensitive).
        let mut disposition: Option<(usize, String)> = None;
        let mut offset = 0usize;
        for line in header.split('\n') {
            let line_trim = line.trim_end_matches('\r');
            if let Some((k, v)) = line_trim.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    disposition = Some((offset, line_trim.to_string()));
                    let _ = v;
                    break;
                }
            }
            offset += line.len() + 1;
        }
        let Some((line_off, line)) = disposition else { continue };
        // Parameter name=/filename=, dikutip atau token, dengan
        // rentang token nama di body asli.
        let parse_param = |param: &str|
            -> Option<(String, std::ops::Range<usize>)> {
            let lower = line.to_ascii_lowercase();
            let mut search = 0usize;
            while let Some(rel) = lower[search..].find(param) {
                let at = search + rel;
                let before_ok = at == 0
                    || matches!(lower.as_bytes()[at - 1],
                                b';' | b' ' | b'\t');
                let mut j = at + param.len();
                while j < line.len()
                    && matches!(line.as_bytes()[j], b' ' | b'\t') {
                    j += 1;
                }
                if !before_ok || j >= line.len()
                    || line.as_bytes()[j] != b'=' {
                    search = at + param.len();
                    continue;
                }
                j += 1;
                while j < line.len()
                    && matches!(line.as_bytes()[j], b' ' | b'\t') {
                    j += 1;
                }
                if j < line.len() && line.as_bytes()[j] == b'"' {
                    let start = j + 1;
                    let mut value = String::new();
                    let mut k = start;
                    while k < line.len() {
                        match line.as_bytes()[k] {
                            b'\\' if k + 1 < line.len() => {
                                value.push(line.as_bytes()[k + 1] as char);
                                k += 2;
                            }
                            b'"' => break,
                            c => { value.push(c as char); k += 1; }
                        }
                    }
                    let abs = part_start + line_off;
                    return Some((value, abs + start..abs + k));
                }
                let start = j;
                while j < line.len()
                    && !matches!(line.as_bytes()[j],
                                 b';' | b' ' | b'\t' | b'\r') {
                    j += 1;
                }
                let abs = part_start + line_off;
                return Some((line[start..j].to_string(),
                             abs + start..abs + j));
            }
            None
        };
        let Some((name, name_range)) = parse_param("name") else {
            continue;
        };
        let is_file = parse_param("filename").is_some();
        let value_range = part_start + content_off..part_end;
        let value = if is_file {
            String::new()
        } else {
            String::from_utf8_lossy(&body[value_range.clone()])
                .trim().to_string()
        };
        fields.push(MultipartField {
            name, value, value_range, name_range, is_file,
        });
    }
    Ok(fields)
}
/// Transcription multipart raw: field model dibaca dari form, body diteruskan
/// apa adanya dengan nilai model diganti model upstream.
async fn media_transcriptions(State(st): State<Shared>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    let ctype = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !ctype.contains("multipart/form-data") {
        // JSON lama tetap diterima lewat jalur media biasa.
        let v: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
        return media_proxy(&st, &headers, v, "audio/transcriptions").await;
    }
    // Parse per boundary: field model/duration hanya dari
    // header part, bukan teks serupa di dalam isi file audio.
    let parsed_fields = parse_multipart_fields(&body, &ctype);
    let fields: Vec<MultipartField> = parsed_fields.clone()
        .unwrap_or_default();
    let text_fields: Vec<&MultipartField> = fields.iter()
        .filter(|f| !f.is_file).collect();
    let model_fields: Vec<&MultipartField> = text_fields.iter()
        .filter(|f| f.name.eq_ignore_ascii_case("model")
            || f.name.eq_ignore_ascii_case("model_id"))
        .copied().collect();
    let model_field = model_fields.first()
        .map(|f| f.value.clone()).unwrap_or_default();
    let fake = json!({"model": model_field});
    let model = media_effective_model(&st, &fake);
    // Estimasi dari ukuran file + field duration form terbesar
    // bila ada, bukan 8192 datar untuk audio sepanjang apa pun.
    let duration_fields: Vec<&MultipartField> = text_fields.iter()
        .filter(|f| DURATION_SECONDS_FIELDS.iter()
                .chain(DURATION_MS_FIELDS)
                .any(|n| f.name.eq_ignore_ascii_case(n)))
        .copied().collect();
    let duration_hint = duration_fields.iter().filter_map(|f| {
        let is_ms = DURATION_MS_FIELDS.iter()
            .any(|n| f.name.eq_ignore_ascii_case(n));
        if is_ms {
            duration_ms_seconds_value(&json!(f.value))
        } else {
            duration_seconds_value(&json!(f.value))
        }
    }).fold(None::<f64>, |best, secs| {
        Some(best.map(|b: f64| b.max(secs)).unwrap_or(secs))
    });
    let est = transcription_estimate_tokens(body.len(), duration_hint);
    let (gw, reservation) = match gateway_auth_reserve_media(
        &st, &headers, &model, est, "audio/transcriptions") {
        Ok(v) => v, Err(r) => return r };
    // Sama seperti chat/media lain: database lama belum didekripsi =
    // 423, jangan kirim key kosong/ciphertext ke upstream lalu
    // meng-cooldown key terenkripsi karena 401 upstream.
    if encryption_locked(&st) {
        release_gateway_reservation(&st, gw, reservation);
        return locked_response();
    }
    // Duplikat field model/model_id atau duration yang sama,
    // multipart rusak, dan duration tidak valid ditolak:
    // upstream tidak boleh menafsirkan field kedua yang tidak
    // ikut dinilai auth/reservasi di sini.
    let duplicate_field = {
        let mut seen: Vec<String> = Vec::new();
        let mut dup: Option<String> = None;
        for f in text_fields.iter().filter(|f|
            f.name.eq_ignore_ascii_case("model")
            || f.name.eq_ignore_ascii_case("model_id")
            || DURATION_SECONDS_FIELDS.iter()
                .chain(DURATION_MS_FIELDS)
                .any(|n| f.name.eq_ignore_ascii_case(n))) {
            // model dan model_id adalah field yang sama.
            let key = if f.name.eq_ignore_ascii_case("model")
                || f.name.eq_ignore_ascii_case("model_id") {
                "model".to_string()
            } else {
                f.name.to_ascii_lowercase()
            };
            if seen.contains(&key) { dup = Some(f.name.clone()); break; }
            seen.push(key);
        }
        dup
    };
    let invalid_duration = duration_fields.iter().find(|f| {
        let is_ms = DURATION_MS_FIELDS.iter()
            .any(|n| f.name.eq_ignore_ascii_case(n));
        let secs = if is_ms {
            duration_ms_raw_seconds(&json!(f.value))
        } else {
            duration_raw_seconds(&json!(f.value))
        };
        secs.map(|x| !(x > 0.0 && x <= 86_400.0)).unwrap_or(true)
    }).map(|f| f.name.clone());
    if let Err(e) = &parsed_fields {
        release_gateway_reservation(&st, gw, reservation);
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":e,"code":"invalid_multipart"}}))).into_response();
    }
    if let Some(name) = duplicate_field {
        release_gateway_reservation(&st, gw, reservation);
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":format!("field multipart {} duplikat, kirim satu saja", name),
            "code":"duplicate_multipart_field","param":name}}))).into_response();
    }
    if let Some(name) = invalid_duration {
        release_gateway_reservation(&st, gw, reservation);
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":format!("field multipart {} tidak valid: durasi harus >0 dan <=24 jam", name),
            "code":"invalid_generation_params","param":name}}))).into_response();
    }
    // Combo transkripsi sah: nama combo tanpa garis miring
    // di-expand media_targets ke membernya, sama seperti media lain.
    let is_combo = find_combo(&list_combos(&st), &model).is_some();
    if model.trim().is_empty()
        || (!is_combo && model.split_once('/').map(|(_, r)| r.trim().is_empty()).unwrap_or(true)) {
        release_gateway_reservation(&st, gw, reservation);
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{
            "message":"model transkripsi wajib diisi format prefix/model atau nama combo","code":"model_required"}}))).into_response();
    }
    let restrictions = gateway_restrictions(&st, gw)
        .filter(|(am, ap)| !am.is_empty() || !ap.is_empty());
    let targets = media_targets(&st, &model, restrictions.as_ref());
    let mut last: Option<Response> = None;
    'targets: for target in &targets {
        if let Some(reason) = media_unsupported_reason(target, "audio/transcriptions") {
            last = Some((StatusCode::NOT_IMPLEMENTED, Json(json!({"error":{
                "message":reason,"type":"not_supported","code":"media_not_supported",
                "provider":target.provider_id}}))).into_response());
            continue;
        }
        let pick = pick_pool(&st, target);
        if pick.keys.is_empty() {
            let (status, body_err, _) = pool_empty_error(target, &pick);
            last = Some((StatusCode::from_u16(status).unwrap_or(StatusCode::UNAUTHORIZED),
                Json(body_err)).into_response());
            continue;
        }
        let url = media_url(target, "audio/transcriptions");
        for key in &pick.keys {
            if !reserve_pool_key(&st, key) { continue; }
            // Ganti nilai field model prefix/model menjadi model
            // upstream pada rentang byte field itu persis; isi
            // file dan field lain tidak disentuh.
            let mut payload = body.to_vec();
            if let Some(field) = model_fields.first() {
                payload.splice(field.value_range.clone(),
                               target.model.bytes());
            }
            let started = Instant::now();
            let _permit = match st.upstream_sem.clone().acquire_owned().await {
                Ok(p) => p, Err(_) => break 'targets };
            match apply_auth(&st, st.client.post(&url), target, &key.api_key)
                .header(header::CONTENT_TYPE, &ctype)
                .timeout(std::time::Duration::from_secs(180))
                .body(payload).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after = parse_retry_after(
                        resp.headers().get(header::RETRY_AFTER).and_then(|v| v.to_str().ok()), status.as_u16());
                    let rct = resp.headers().get(header::CONTENT_TYPE).cloned();
                    let bytes = read_body_limited(resp, 32 * 1024 * 1024).await.unwrap_or_default();
                    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                    let reported = reported_usage_components(&parsed);
                    let (tin, tout) = if status.is_success() {
                        // Tanpa/parsial usage: floor per komponen ke
                        // estimasi durasi/ukuran + durasi respons.
                        let mut floor = reservation.0.max(est);
                        if let Some(secs) = media_duration_seconds(&parsed) {
                            floor = floor.max(
                                duration_token_estimate(secs, 1));
                        }
                        let text_tokens = parsed.get("text")
                            .and_then(|t| t.as_str())
                            .map(estimate_text_tokens).unwrap_or(1);
                        reconcile_usage(reported, floor, text_tokens, floor)
                    } else {
                        (reported.0.or(reported.2).unwrap_or(0),
                         reported.1.unwrap_or(0))
                    };
                    record_result_gw(&st, target, key, status.as_u16(),
                        started.elapsed().as_millis() as i64, tin, tout, retry_after, gw);
                    let mut builder = Response::builder().status(status);
                    if let Some(ct) = rct { builder = builder.header(header::CONTENT_TYPE, ct); }
                    let out = builder.body(Body::from(bytes)).unwrap();
                    if status.is_success() {
                        release_gateway_reservation(&st, gw, reservation);
                        return out;
                    }
                    last = Some(out);
                    if matches!(status.as_u16(), 401 | 403 | 429) || status.as_u16() >= 500 {
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    record_result_gw(&st, target, key, 0, started.elapsed().as_millis() as i64, 0, 0, None, gw);
                    last = Some((StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":redact_secrets(&e.to_string())}}))).into_response());
                    continue;
                }
            }
        }
    }
    release_gateway_reservation(&st, gw, reservation);
    last.unwrap_or_else(|| (StatusCode::NOT_FOUND, Json(json!({"error":{"message":format!("Provider tidak ditemukan untuk model {}", model)}}))).into_response())
}

// ---------- Pool API Key ----------
fn owner_display_db(_st: &Shared, db: &Connection, owner: &str) -> String {
    if let Some(cid) = custom_owner_id(owner) {
        if let Ok(name) = db.query_row("SELECT name FROM custom_providers WHERE id=?1", params![cid], |r| r.get::<_, String>(0)) {
            return name;
        }
        return canonical_pool_owner(owner);
    }
    owner.to_string()
}
fn owner_display(st: &Shared, owner: &str) -> String {
    if let Some(cid) = custom_owner_id(owner) {
        if let Some(cp) = list_custom(st).into_iter().find(|c| c.id == cid) { return cp.name; }
        return canonical_pool_owner(owner);
    }
    owner.to_string()
}
fn no_store_json(status: StatusCode, v: Value) -> Response {
    let mut resp = (status, Json(v)).into_response();
    resp.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    resp
}
/// Hapus key pool beserta stats, quota, health, dan sisa legacy.
fn delete_pool_key_db(db: &Connection, id: i64) -> Result<usize, String> {
    let row: Option<(String, String)> = db.query_row(
        "SELECT owner, api_key FROM pool_keys WHERE id=?1", params![id],
        |r| Ok((r.get(0)?, r.get(1)?))).ok();
    let Some((owner, key)) = row else { return Ok(0) };
    let n = db.execute("DELETE FROM pool_keys WHERE id=?1", params![id]).map_err(|e| e.to_string())?;
    let _ = db.execute("DELETE FROM pool_stats WHERE key_id=?1", params![id]);
    let _ = db.execute("DELETE FROM quota_cache WHERE key_id=?1", params![id]);
    let _ = db.execute("DELETE FROM health_results WHERE key_id=?1", params![id]);
    for variant in [owner.clone(), canonical_pool_owner(&owner)] {
        let _ = db.execute("DELETE FROM provider_keys WHERE provider_id=?1 AND api_key=?2", params![variant, key]);
    }
    if let Some(cid) = custom_owner_id(&owner) {
        let _ = db.execute("UPDATE custom_providers SET api_key='' WHERE id=?1 AND api_key=?2", params![cid, key]);
    }
    Ok(n)
}
fn delete_owner_pool_db(db: &Connection, owner: &str) {
    // Semua ejaan owner yang sama ("custom:01" = "custom:1").
    let owner = canonical_pool_owner(owner);
    for key in pool_keys_for(db, &owner) {
        let _ = db.execute("DELETE FROM pool_stats WHERE key_id=?1", params![key.id]);
        let _ = db.execute("DELETE FROM quota_cache WHERE key_id=?1", params![key.id]);
        let _ = db.execute("DELETE FROM health_results WHERE key_id=?1", params![key.id]);
        let _ = db.execute("DELETE FROM pool_keys WHERE id=?1", params![key.id]);
    }
    let _ = db.execute("DELETE FROM quota_cache WHERE owner=?1", params![owner]);
    let _ = db.execute("DELETE FROM health_results WHERE owner=?1", params![owner]);
    let _ = db.execute("DELETE FROM pool_keys WHERE owner=?1", params![owner]);
    let _ = db.execute("DELETE FROM provider_keys WHERE provider_id=?1", params![owner]);
    if custom_owner_id(&owner).is_some() {
        // Sisa varian legacy di tabel tanpa key_id.
        for table in ["quota_cache", "health_results", "pool_settings"] {
            if let Ok(mut stmt) = db.prepare(&format!(
                "SELECT DISTINCT owner FROM {} WHERE lower(owner) LIKE 'custom:%'", table)) {
                let variants: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0))
                    .map(|it| it.filter_map(|r| r.ok())
                        .filter(|o| canonical_pool_owner(o) == owner)
                        .collect()).unwrap_or_default();
                for variant in variants {
                    let _ = db.execute(&format!(
                        "DELETE FROM {} WHERE owner=?1", table), params![variant]);
                }
            }
        }
        if let Ok(mut stmt) = db.prepare(
            "SELECT DISTINCT provider_id FROM provider_keys WHERE lower(provider_id) LIKE 'custom:%'") {
            let variants: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0))
                .map(|it| it.filter_map(|r| r.ok())
                    .filter(|o| canonical_pool_owner(o) == owner)
                    .collect()).unwrap_or_default();
            for variant in variants {
                let _ = db.execute(
                    "DELETE FROM provider_keys WHERE provider_id=?1", params![variant]);
            }
        }
    }
}
fn owner_valid(st: &Shared, owner: &str) -> bool {
    if let Some(cid) = custom_owner_id(owner) {
        return list_custom(st).iter().any(|c| c.id == cid);
    }
    false
}
/// Nama otomatis melanjutkan nomor terbesar yang sudah ada.
fn next_auto_label(db: &Connection, owner: &str, display: &str) -> String {
    let keys = pool_keys_for(db, owner);
    let mut max_n = 0i64;
    for key in &keys {
        if let Some(n) = key.label.rsplit(' ').next()
            .and_then(|t| t.parse::<i64>().ok()) {
            if key.label.starts_with(display) { max_n = max_n.max(n); }
        }
    }
    format!("{} {}", display, max_n.max(keys.len() as i64) + 1)
}
fn validate_pool_label(label: &str) -> Result<String, String> {
    let label = label.trim();
    if label.is_empty() { return Err("label tidak boleh kosong".into()); }
    if label.chars().count() > 120 {
        return Err("label terlalu panjang (maks 120 karakter)".into());
    }
    if label.chars().any(|c| c.is_control() || is_bidi_control(c)) {
        return Err("label mengandung karakter kontrol".into());
    }
    Ok(label.to_string())
}
fn pool_insert(db: &Connection, owner: &str, display: &str, label: Option<&str>, key: &str,
               priority: i64, rate_limit_rpm: i64) -> Result<i64, String> {
    // Selalu simpan owner kanonis, ejaan apa pun yang masuk.
    let owner = &canonical_pool_owner(owner);
    let label = match label.map(|l| l.trim()).filter(|l| !l.is_empty()) {
        Some(l) => validate_pool_label(l)?,
        None => next_auto_label(db, owner, display),
    };
    let key = strip_bearer_prefix(key);
    if key.trim().is_empty() { return Err("API key kosong".into()); }
    if key.chars().count() > 16384 { return Err("API key terlalu panjang".into()); }
    if label.chars().count() > 120 { return Err("label terlalu panjang".into()); }
    if pool_key_exists(db, owner, key.trim()) { return Err("key sudah ada di pool provider ini".into()); }
    db.execute("INSERT INTO pool_keys(owner,label,api_key,priority,rate_limit_rpm,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
        params![owner, label, enc_value(key.trim()), priority.clamp(-1000, 1000), rate_limit_rpm.clamp(0, 100000), now_secs()])
        .map(|_| db.last_insert_rowid()).map_err(|e| e.to_string())
}
fn pool_key_json(k: &PoolKey) -> Value {
    let now = now_secs();
    let status = if !k.enabled { "nonaktif" } else if k.cooldown_until > now { "istirahat" } else { "sehat" };
    json!({"id":k.id,"owner":canonical_pool_owner(&k.owner),"label":k.label,"masked":mask_key(&k.api_key),
        "last4":k.api_key.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>(),
        "enabled":k.enabled,"status":status,"priority":k.priority,"rate_limit_rpm":k.rate_limit_rpm,
        "cooldown_until":k.cooldown_until,"cooldown_secs":(k.cooldown_until-now).max(0),
        "fail_count":k.fail_count,"last_error":k.last_error,"last_used_at":k.last_used_at,
        "today":{"requests":k.today_requests,"errors":k.today_errors,"tokens":k.today_tokens,
                 "avg_latency_ms":k.avg_latency_ms}})
}
fn pool_groups(st: &Shared) -> Vec<Value> {
    let owners: Vec<String> = {
        let db = lock_db(&st);
        let mut stmt = match db.prepare("SELECT DISTINCT owner FROM pool_keys ORDER BY owner") {
            Ok(s) => s, Err(_) => return Vec::new(),
        };
        let mut owners: Vec<String> = Vec::new();
        for owner in stmt.query_map([], |r| r.get::<_, String>(0))
            .map(|it| it.filter_map(|r| r.ok()).collect::<Vec<_>>())
            .unwrap_or_default() {
            let canon = canonical_pool_owner(&owner);
            if custom_owner_id(&canon).is_some() && !owners.contains(&canon) {
                owners.push(canon);
            }
        }
        owners
    };
    owners.into_iter().map(|owner| {
        let (keys, (strategy, sticky), name) = {
            let db = lock_db(&st);
            (pool_keys_for(&db, &owner), pool_strategy(&db, &owner), owner_display_db(st, &db, &owner))
        };
        let now = now_secs();
        let healthy = keys.iter().filter(|k| k.enabled && k.cooldown_until <= now).count();
        let enabled = keys.iter().filter(|k| k.enabled).count();
        let resting = keys.iter().filter(|k| k.enabled && k.cooldown_until > now).count();
        json!({"owner":owner,"name":name,
            "custom":owner.starts_with("custom:"),
            "strategy":strategy,"sticky":sticky,
            "total":keys.len(),"healthy":healthy,"enabled":enabled,
            "disabled":keys.len()-enabled,"resting":resting,
            "keys":keys.iter().map(pool_key_json).collect::<Vec<_>>()})
    }).collect()
}
async fn api_pool(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let groups = pool_groups(&st);
    // Daftar datar satu list untuk UI: semua key semua provider, tiap key
    // membawa nama provider pemiliknya. groups tetap ada untuk strategi.
    let mut keys: Vec<Value> = Vec::new();
    for g in &groups {
        if let Some(arr) = g["keys"].as_array() {
            for k in arr {
                let mut k = k.clone();
                k["owner_name"] = g["name"].clone();
                k["custom"] = g["custom"].clone();
                keys.push(k);
            }
        }
    }
    (StatusCode::OK, Json(json!({"groups":groups,"keys":keys}))).into_response()
}
#[derive(Deserialize)]
struct PoolAddBody { api_key: String, #[serde(default)] label: Option<String>,
    #[serde(default)] priority: i64, #[serde(default)] rate_limit_rpm: i64 }
async fn api_pool_add(State(st): State<Shared>, headers: HeaderMap, Path(owner): Path<String>, Json(b): Json<PoolAddBody>) -> Response {
    let owner = canonical_pool_owner(&owner);
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if b.api_key.trim().is_empty() { return (StatusCode::BAD_REQUEST, Json(json!({"error":"API key kosong"}))).into_response(); }
    if !owner_valid(&st, &owner) { return (StatusCode::NOT_FOUND, Json(json!({"error":format!("Custom provider {} tidak ditemukan", owner)}))).into_response(); }
    let display = owner_display(&st, &owner);
    let db = lock_db(&st);
    match pool_insert(&db, &owner, &display, b.label.as_deref(), &b.api_key, b.priority, b.rate_limit_rpm) {
        Ok(id) => (StatusCode::OK, Json(json!({"ok":true,"id":id}))).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error":format!("Gagal menambah key, mungkin duplikat: {}", e)}))).into_response(),
    }
}
#[derive(Deserialize)]
struct PoolBulkBody { text: String }
struct BulkEntry {
    line: usize,
    label: Option<String>,
    key: String,
    error: Option<String>,
}
/// Awalan key dikenal: bagian sebelum | yang diawali ini adalah key,
/// bukan nama, jadi baris tidak dipisah dan key tidak terpotong.
fn known_key_prefix(text: &str) -> bool {
    const PREFIXES: &[&str] = &["sk-", "sk_", "sk-ant-", "ghp_", "gho_", "github_pat_",
        "AKIA", "ASIA", "AIza", "xai-", "gsk_", "pplx-", "hf_", "r8_", "tvly-",
        "exa-", "fc-", "sk-proj-", "Bearer ", "bearer "];
    PREFIXES.iter().any(|p| text.starts_with(p))
}
/// Bersihkan awalan "Bearer " (case-insensitive) yang ikut tertempel
/// dari contoh curl/header: yang disimpan key-nya saja.
fn strip_bearer_prefix(key: &str) -> String {
    let t = key.trim();
    // "Bearer" saja bukan key.
    if t.eq_ignore_ascii_case("bearer") { return String::new(); }
    if t.get(..7).map(|h| h.eq_ignore_ascii_case("bearer ")
        || h.eq_ignore_ascii_case("bearer\t")).unwrap_or(false) {
        return t[7..].trim().to_string();
    }
    t.to_string()
}
/// Pisah nama|key bila bagian sebelum | bukan awalan key dikenal dan
/// bukan potongan JSON. Nama boleh berspasi ("Key Utama|sk-...").
/// Selain itu seluruh baris adalah key (key berisi | tidak terpotong).
fn split_bulk_label(line: &str) -> (Option<String>, String) {
    if let Some((name, key)) = line.split_once('|') {
        let name = name.trim();
        let key = key.trim();
        if !name.is_empty() && !key.is_empty()
            && !known_key_prefix(name)
            && !name.chars().any(|c| c == '{' || c == '}' || c == '[' || c == ']'
                || c == '"' || c == '=' || c == ':')
            && name.chars().count() <= 120 {
            return (Some(name.to_string()), strip_bearer_prefix(key));
        }
    }
    (None, strip_bearer_prefix(line))
}
/// JSON masih mungkin lengkap dengan baris berikutnya? Hanya bila
/// kurung belum seimbang atau string belum tertutup. JSON yang sudah
/// seimbang tapi tidak valid (mis. ada teks ekstra sesudah }) tidak
/// akan sembuh dengan menelan baris sah berikutnya.
fn json_maybe_incomplete(buf: &str) -> bool {
    let (mut depth, mut in_str, mut esc) = (0i64, false, false);
    for c in buf.chars() {
        if in_str {
            if esc { esc = false; }
            else if c == '\\' { esc = true; }
            else if c == '"' { in_str = false; }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
    }
    in_str || depth > 0
}
/// Parse bulk add: satu entri per baris, kecuali JSON yang dimulai
/// { atau [ (boleh diawali nama|) digabung antarbaris sampai JSON
/// valid dan disimpan utuh sebagai satu key. JSON yang tidak pernah
/// valid dilaporkan gagal, potongannya tidak disimpan.
fn parse_bulk_entries(text: &str) -> Vec<BulkEntry> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let start_line = i + 1;
        let line = lines[i].trim();
        i += 1;
        if line.is_empty() {
            out.push(BulkEntry { line: start_line, label: None,
                key: String::new(), error: Some("kosong".into()) });
            continue;
        }
        // Label >120 karakter: gagal per entri, bukan seluruh baris
        // (label|key) disimpan jadi satu key raksasa. Hanya bila
        // bagian sesudah | memang tampak key/JSON, supaya key sah
        // yang mengandung | tidak ikut ditolak.
        if let Some((name, key)) = line.split_once('|') {
            let name = name.trim(); let key = key.trim();
            if name.chars().count() > 120 && !key.is_empty()
                && !known_key_prefix(name)
                && !name.chars().any(|c| matches!(c, '{' | '}' | '[' | ']' | '"' | '=' | ':'))
                && (known_key_prefix(key) || key.starts_with('{') || key.starts_with('[')) {
                out.push(BulkEntry { line: start_line, label: None,
                    key: strip_bearer_prefix(key),
                    error: Some("label terlalu panjang (maks 120 karakter), tidak disimpan".into()) });
                continue;
            }
        }
        let (label, rest) = split_bulk_label(line);
        if rest.trim().is_empty() {
            out.push(BulkEntry { line: start_line, label,
                key: String::new(),
                error: Some("key kosong (Bearer saja bukan key), tidak disimpan".into()) });
            continue;
        }
        if rest.starts_with('{') || rest.starts_with('[') {
            let mut buf = rest.to_string();
            let mut parsed = serde_json::from_str::<Value>(&buf).ok();
            while parsed.is_none() && json_maybe_incomplete(&buf) && i < lines.len() {
                buf.push('\n');
                buf.push_str(lines[i]);
                i += 1;
                parsed = serde_json::from_str::<Value>(&buf).ok();
            }
            match parsed {
                Some(v) => out.push(BulkEntry { line: start_line, label,
                    key: v.to_string(), error: None }),
                None => out.push(BulkEntry { line: start_line, label,
                    key: buf, error: Some("JSON tidak valid, tidak disimpan".into()) }),
            }
            continue;
        }
        out.push(BulkEntry { line: start_line, label, key: rest, error: None });
    }
    out
}
async fn api_pool_bulk(State(st): State<Shared>, headers: HeaderMap, Path(owner): Path<String>, Json(b): Json<PoolBulkBody>) -> Response {
    let owner = canonical_pool_owner(&owner);
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if !owner_valid(&st, &owner) { return (StatusCode::NOT_FOUND, Json(json!({"error":format!("Custom provider {} tidak ditemukan", owner)}))).into_response(); }
    if b.text.len() > 1_000_000 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"Bulk terlalu besar (maks 1 MB teks)"}))).into_response();
    }
    let entries = parse_bulk_entries(&b.text);
    if entries.len() > 500 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"Bulk maksimal 500 entri per tambah massal, tidak ada yang disimpan"}))).into_response();
    }
    let display = owner_display(&st, &owner);
    let db = lock_db(&st);
    let (mut added, mut duplicates, mut empty, mut failed) = (0i64, 0i64, 0i64, 0i64);
    let mut empty_lines: Vec<usize> = Vec::new();
    let mut results = Vec::new();
    for entry in entries {
        if let Some(err) = &entry.error {
            if err == "kosong" {
                // Dilaporkan lewat empty + empty_lines supaya indeks
                // results entri non-kosong tidak bergeser.
                empty += 1; empty_lines.push(entry.line);
                continue;
            }
            failed += 1;
            results.push(json!({"line":entry.line,"label":entry.label,
                "masked":mask_key(&entry.key),
                "ok":false,"result":err,"error":err}));
            continue;
        }
        if pool_key_exists(&db, &owner, &entry.key) {
            duplicates += 1;
            // Label laporan = label key yang sudah ada, bukan
            // label baru yang tidak jadi disimpan.
            let existing_label = pool_keys_for(&db, &owner).into_iter()
                .find(|k| k.api_key == entry.key)
                .map(|k| k.label);
            results.push(json!({"line":entry.line,
                "label":existing_label.or(entry.label.clone()),
                "masked":mask_key(&entry.key),"ok":false,
                "result":"duplikat","error":"key sudah ada di pool provider ini"}));
            continue;
        }
        match pool_insert(&db, &owner, &display, entry.label.as_deref(), &entry.key, 0, 0) {
            Ok(id) => {
                added += 1;
                let saved_label: String = db.query_row("SELECT label FROM pool_keys WHERE id=?1", params![id], |r| r.get(0)).unwrap_or_default();
                results.push(json!({"line":entry.line,"id":id,"label":saved_label,
                    "masked":mask_key(&entry.key),"ok":true,"result":"masuk","error":Value::Null}));
            }
            Err(e) => {
                failed += 1;
                results.push(json!({"line":entry.line,"label":entry.label,
                    "masked":mask_key(&entry.key),"ok":false,
                    "result":format!("gagal: {}", e),"error":e}));
            }
        }
    }
    (StatusCode::OK, Json(json!({"ok":true,"added":added,"duplicates":duplicates,
        "empty":empty,"empty_lines":empty_lines,"failed":failed,"results":results}))).into_response()
}

#[derive(Deserialize)]
struct PoolBulkActionBody {
    #[serde(default, alias = "provider", alias = "provider_id")]
    owner: Option<String>,
    #[serde(default)] action: String,
    #[serde(default)] ids: Vec<i64>,
}
/// Aksi massal Pool Key: POST /api/pool/bulk
/// {owner|provider|provider_id, action: test|enable|disable|delete, ids:[...]}.
/// Hanya key milik owner itu yang disentuh; id provider lain / tidak ada
/// dilaporkan gagal per key, tidak pernah ikut terhapus/ternonaktif.
/// delete/disable dalam satu transaksi. Laporan per key {id,label,ok,error}.
async fn api_pool_bulk_action(State(st): State<Shared>, headers: HeaderMap,
                              Json(b): Json<PoolBulkActionBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let owner = b.owner.as_deref().map(canonical_pool_owner).unwrap_or_default();
    if owner.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"owner/provider wajib diisi"}))).into_response();
    }
    if !matches!(b.action.as_str(), "test" | "enable" | "disable" | "delete") {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"action harus test, enable, disable, atau delete"}))).into_response();
    }
    if b.ids.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"ids kosong, pilih minimal satu key"}))).into_response();
    }
    if b.ids.len() > 500 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"ids maksimal 500 key per aksi massal"}))).into_response();
    }
    // Dedupe, urutan pilihan user dipertahankan untuk laporan.
    let mut ids: Vec<i64> = Vec::new();
    for id in &b.ids { if !ids.contains(id) { ids.push(*id); } }
    let fail = |id: i64, label: Option<String>, error: &str| -> Value {
        json!({"id":id,"label":label,"ok":false,"error":error})
    };
    let results: Vec<Value> = if b.action == "test" {
        // Ambil key milik owner ini saja; sisanya gagal per key.
        let (mut by_id, mut prelim): (HashMap<i64, PoolKey>, HashMap<i64, Value>) =
            (HashMap::new(), HashMap::new());
        {
            let db = lock_db(&st);
            let owned: HashMap<i64, PoolKey> = pool_keys_for(&db, &owner)
                .into_iter().map(|k| (k.id, k)).collect();
            for id in &ids {
                match owned.get(id) {
                    Some(k) => { by_id.insert(*id, k.clone()); }
                    None => {
                        let row: Option<(String, String)> = db.query_row(
                            "SELECT owner,label FROM pool_keys WHERE id=?1",
                            params![id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
                        prelim.insert(*id, match row {
                            Some((_, label)) => fail(*id, Some(label),
                                "key bukan milik provider ini"),
                            None => fail(*id, None, "key tidak ditemukan"),
                        });
                    }
                }
            }
        }
        let keys: Vec<PoolKey> = ids.iter().filter_map(|id| by_id.get(id).cloned()).collect();
        let tested: Vec<Value> = test_pool_keys_deadline(&st, keys,
            std::time::Duration::from_secs(BULK_TEST_BUDGET_SECS)).await;
        let mut tested_by_id: HashMap<i64, Value> = HashMap::new();
        for v in tested {
            if let Some(id) = v["id"].as_i64() { tested_by_id.insert(id, v); }
        }
        ids.iter().map(|id| {
            if let Some(v) = prelim.get(id) { return v.clone(); }
            tested_by_id.get(id).cloned()
                .unwrap_or_else(|| fail(*id, None, "tes key gagal dijalankan"))
        }).collect()
    } else {
        // disable/delete: satu transaksi untuk semua key yang sah.
        let db = lock_db(&st);
        if let Err(e) = db.execute_batch("BEGIN IMMEDIATE") {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,
                "error":format!("transaksi gagal dimulai: {}", e)}))).into_response();
        }
        let mut out: Vec<Value> = Vec::new();
        let mut fatal: Option<String> = None;
        for id in &ids {
            let row: Option<(String, String)> = db.query_row(
                "SELECT owner,label FROM pool_keys WHERE id=?1",
                params![id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
            let (key_owner, label) = match row {
                Some(v) => v,
                None => { out.push(fail(*id, None, "key tidak ditemukan")); continue; }
            };
            if canonical_pool_owner(&key_owner) != owner {
                out.push(fail(*id, Some(label), "key bukan milik provider ini"));
                continue;
            }
            let r = if b.action == "enable" {
                db.execute("UPDATE pool_keys SET enabled=1, owner=?2 WHERE id=?1",
                    params![id, owner]).map_err(|e| e.to_string())
            } else if b.action == "disable" {
                db.execute("UPDATE pool_keys SET enabled=0, owner=?2 WHERE id=?1",
                    params![id, owner]).map_err(|e| e.to_string())
            } else {
                delete_pool_key_db(&db, *id)
            };
            match r {
                Ok(_) => out.push(json!({"id":id,"label":label,"ok":true,"error":Value::Null})),
                Err(e) => { fatal = Some(e); break; }
            }
        }
        if let Some(e) = fatal {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,
                "error":format!("aksi massal dibatalkan, tidak ada perubahan: {}", e)}))).into_response();
        }
        if let Err(e) = db.execute_batch("COMMIT") {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,
                "error":format!("aksi massal gagal disimpan: {}", e)}))).into_response();
        }
        out
    };
    let succeeded = results.iter().filter(|r| r["ok"] == true).count();
    let failed = results.len() - succeeded;
    // ids duplikat didedupe sebelum aksi; jumlahnya dilaporkan
    // jujur, bukan hilang diam-diam dari total.
    (StatusCode::OK, Json(json!({"ok":true,"owner":owner,"action":b.action,
        "total":results.len(),"requested":b.ids.len(),
        "duplicates":b.ids.len() - ids.len(),
        "succeeded":succeeded,"failed":failed,
        "results":results}))).into_response()
}
#[derive(Deserialize)]
struct PoolEditBody { #[serde(default)] label: Option<String>, #[serde(default)] priority: Option<i64>,
    #[serde(default)] rate_limit_rpm: Option<i64>, #[serde(default)] enabled: Option<bool> }
async fn api_pool_edit(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<PoolEditBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    let exists: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE id=?1", params![id], |r| r.get(0)).unwrap_or(0);
    if exists == 0 { return (StatusCode::NOT_FOUND, Json(json!({"error":"Key pool tidak ditemukan"}))).into_response(); }
    if let Some(raw_label) = b.label.as_deref() {
        // Label yang dikirim wajib valid: kosong/terlalu panjang/
        // kontrol ditolak 400, bukan diam-diam diabaikan/disimpan.
        let label = match validate_pool_label(raw_label) {
            Ok(l) => l,
            Err(e) => return (StatusCode::BAD_REQUEST,
                Json(json!({"error":e}))).into_response(),
        };
        if let Err(e) = db.execute("UPDATE pool_keys SET label=?2 WHERE id=?1",
            params![id, label]) {
            return (StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":e.to_string()}))).into_response();
        }
    }
    if let Some(v) = b.priority { let _ = db.execute("UPDATE pool_keys SET priority=?2 WHERE id=?1", params![id, v.clamp(-1000, 1000)]); }
    if let Some(v) = b.rate_limit_rpm { let _ = db.execute("UPDATE pool_keys SET rate_limit_rpm=?2 WHERE id=?1", params![id, v.clamp(0, 100000)]); }
    if let Some(v) = b.enabled { let _ = db.execute("UPDATE pool_keys SET enabled=?2 WHERE id=?1", params![id, v as i64]); }
    (StatusCode::OK, Json(json!({"ok":true}))).into_response()
}
async fn api_pool_delete(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match delete_pool_key_db(&db, id) {
        Ok(0) => (StatusCode::NOT_FOUND, Json(json!({"error":"Key pool tidak ditemukan"}))).into_response(),
        Ok(_) => (StatusCode::OK, Json(json!({"ok":true}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e}))).into_response(),
    }
}
async fn api_pool_wake(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match db.execute("UPDATE pool_keys SET cooldown_until=0, fail_count=0, last_error='' WHERE id=?1", params![id]) {
        Ok(0) => (StatusCode::NOT_FOUND, Json(json!({"error":"Key pool tidak ditemukan"}))).into_response(),
        Ok(_) => (StatusCode::OK, Json(json!({"ok":true}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}
/// Key utuh hanya dari endpoint ini, terautentikasi, untuk tombol Lihat/Salin.
async fn api_pool_reveal(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match db.query_row("SELECT api_key FROM pool_keys WHERE id=?1", params![id], |r| r.get::<_, String>(0)) {
        Ok(key) => no_store_json(StatusCode::OK, json!({"api_key":dec_value(&key)})),
        Err(_) => (StatusCode::NOT_FOUND, Json(json!({"error":"Key pool tidak ditemukan"}))).into_response(),
    }
}
#[derive(Deserialize)]
struct PoolSettingsBody { strategy: String, #[serde(default = "def_sticky")] sticky: i64 }
fn def_sticky() -> i64 { 1 }
async fn api_pool_settings(State(st): State<Shared>, headers: HeaderMap, Path(owner): Path<String>, Json(b): Json<PoolSettingsBody>) -> Response {
    let owner = canonical_pool_owner(&owner);
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if !matches!(b.strategy.as_str(), "priority" | "round_robin" | "quota" | "latency" | "weighted_random") {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"Strategi tidak dikenal"}))).into_response();
    }
    if !owner_valid(&st, &owner) { return (StatusCode::NOT_FOUND, Json(json!({"error":format!("Custom provider {} tidak ditemukan", owner)}))).into_response(); }
    let db = lock_db(&st);
    match db.execute("INSERT INTO pool_settings(owner,strategy,sticky) VALUES(?1,?2,?3) ON CONFLICT(owner) DO UPDATE SET strategy=?2, sticky=?3",
        params![owner, b.strategy, b.sticky.clamp(1, 100)]) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok":true}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}
/// Tes manual satu key: GET daftar model upstream sesuai format provider.
fn record_key_health(st: &Shared, key: &PoolKey, ok: bool, status: u16, latency_ms: i64, error: &str) {
    // Key nonaktif tidak pernah di-cooldown/diubah health-nya oleh tes.
    if key.id <= 0 || !key.enabled { return; }
    let db = lock_db(&st);
    let _ = db.execute("INSERT INTO health_results(owner,key_id,label,ok,status,latency_ms,error,checked_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
        ON CONFLICT(owner,key_id) DO UPDATE SET label=?3,ok=?4,status=?5,latency_ms=?6,error=?7,checked_at=?8",
        params![canonical_pool_owner(&key.owner), key.id, key.label, ok as i64, status as i64, latency_ms, redact_secrets(error), now_secs()]);
    if ok {
        let _ = db.execute("UPDATE pool_keys SET cooldown_until=0, fail_count=0, last_error='' WHERE id=?1 AND cooldown_until=?2",
            params![key.id, key.cooldown_until]);
    } else if matches!(status, 0 | 401 | 403 | 429) {
        let cd = cooldown_secs(status, key.fail_count);
        let _ = db.execute("UPDATE pool_keys SET fail_count=fail_count+1, cooldown_until=MAX(cooldown_until,?2), last_error=?3 WHERE id=?1",
            params![key.id, now_secs() + cd, format!("tes key HTTP {}", status)]);
    }
}
async fn test_pool_key(st: &Shared, key: &PoolKey) -> Value {
    let started = Instant::now();
    let finish = |st: &Shared, ok: bool, status: u16, error: Option<String>, testable: bool| -> Value {
        let latency = started.elapsed().as_millis() as i64;
        if testable && key.enabled { record_key_health(st, key, ok, status, latency, error.as_deref().unwrap_or("")); }
        json!({"id":key.id,"label":key.label,"ok":ok,"status":status,"testable":testable,
               "latency_ms":latency,"error":error.map(|e| json!(redact_secrets(&e))).unwrap_or(Value::Null)})
    };
    let (base_url, format, extra) = if let Some(cid) = custom_owner_id(&key.owner) {
        match list_custom(st).into_iter().find(|c| c.id == cid) {
            Some(cp) => (cp.base_url, cp.format, cp.headers),
            None => return finish(st, false, 0, Some("Custom provider tidak ditemukan".into()), false),
        }
    } else {
        return finish(st, false, 0, Some("Custom provider tidak ditemukan".into()), false);
    };
    if base_url.is_empty() || base_url.contains('{') {
        return finish(st, false, 0, Some("Base URL kosong atau butuh konfigurasi khusus, tidak bisa dites.".into()), false);
    }
    if let Err(e) = validate_base_url(&base_url) {
        return finish(st, false, 0, Some(e), false);
    }
    let raw = base_url.trim().trim_end_matches('/');
    // models_url menangani .../v1/messages -> .../v1/models (Anthropic,
    // bukan dobel), .../v1/chat/completions -> .../v1/models, Gemini.
    let url = if format == "ollama" {
        let base = raw.strip_suffix("/api/chat").unwrap_or(raw).trim_end_matches('/');
        if base.ends_with("/api/tags") { base.to_string() }
        else if base.ends_with("/v1") { format!("{}/models", base) }
        else { format!("{}/api/tags", base) }
    } else {
        models_url(raw, &format)
    };
    let mut req = st.client.get(&url).timeout(std::time::Duration::from_secs(15));
    for (k, v) in &extra {
        let lk = k.to_ascii_lowercase();
        if matches!(lk.as_str(), "host" | "content-length" | "connection") { continue; }
        req = req.header(k, v);
    }
    req = match format.as_str() {
        "anthropic" => req.header("x-api-key", &key.api_key).header("anthropic-version", "2023-06-01"),
        "gemini" => req.header("x-goog-api-key", &key.api_key),
        _ => req.header(header::AUTHORIZATION, format!("Bearer {}", key.api_key)),
    };
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let ok = (200..300).contains(&status);
            finish(st, ok, status, if ok { None } else { Some(format!("Upstream menjawab HTTP {}", status)) }, true)
        }
        Err(e) => finish(st, false, 0, Some(e.to_string()), true),
    }
}
/// Anggaran total tes massal: harus di bawah timeout UI 180 detik.
/// Tanpa ini 500 key x timeout per key 15 detik / konkurensi 6 bisa
/// berjalan ~21 menit: UI sudah abort, backend tetap mengetes dan
/// mengubah cooldown/health di belakang user.
const BULK_TEST_BUDGET_SECS: u64 = 150;
/// Tes banyak key dengan deadline keseluruhan. Hasil yang selesai
/// dipertahankan; key yang belum selesai saat deadline dilaporkan
/// timeout per key dan future-nya dibatalkan (tidak ada health/cooldown
/// yang ditulis sesudah respons terkirim).
async fn test_pool_keys_deadline(st: &Shared, keys: Vec<PoolKey>,
                                 budget: std::time::Duration) -> Vec<Value> {
    let labels: HashMap<i64, String> = keys.iter().map(|k| (k.id, k.label.clone())).collect();
    let total = keys.len();
    let mut stream = futures_util::stream::iter(keys.into_iter().map(|k| {
        let st = st.clone();
        async move { test_pool_key(&st, &k).await }
    })).buffer_unordered(6);
    let deadline = tokio::time::Instant::now() + budget;
    let mut out: Vec<Value> = Vec::new();
    while out.len() < total {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(v)) => out.push(v),
            Ok(None) => break,
            Err(_) => break, // deadline: sisa dilaporkan timeout di bawah
        }
    }
    if out.len() < total {
        let done: std::collections::HashSet<i64> = out.iter()
            .filter_map(|v| v["id"].as_i64()).collect();
        for (id, label) in &labels {
            if !done.contains(id) {
                out.push(json!({"id":id,"label":label,"ok":false,"status":0,
                    "testable":true,"latency_ms":budget.as_millis() as i64,
                    "error":format!("tes massal timeout setelah {} detik, key ini belum selesai dites",
                        budget.as_secs())}));
            }
        }
    }
    out
}
async fn api_pool_test_one(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let key = { let db = lock_db(&st);
        db.query_row("SELECT owner FROM pool_keys WHERE id=?1", params![id], |r| r.get::<_, String>(0)).ok()
            .and_then(|owner| pool_keys_for(&db, &owner).into_iter().find(|k| k.id == id)) };
    match key {
        Some(k) => (StatusCode::OK, Json(test_pool_key(&st, &k).await)).into_response(),
        None => (StatusCode::NOT_FOUND, Json(json!({"error":"Key pool tidak ditemukan"}))).into_response(),
    }
}
async fn api_pool_test_all(State(st): State<Shared>, headers: HeaderMap, Path(owner): Path<String>) -> Response {
    let owner = canonical_pool_owner(&owner);
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if !owner_valid(&st, &owner) { return (StatusCode::NOT_FOUND, Json(json!({"error":format!("Custom provider {} tidak ditemukan", owner)}))).into_response(); }
    // Sesuai label "Tes semua key aktif": key nonaktif tidak dites.
    let (keys, skipped_disabled) = { let db = lock_db(&st);
        let all = pool_keys_for(&db, &owner);
        let skipped = all.iter().filter(|k| !k.enabled).count();
        (all.into_iter().filter(|k| k.enabled).collect::<Vec<_>>(), skipped) };
    let results: Vec<Value> = test_pool_keys_deadline(&st, keys,
        std::time::Duration::from_secs(BULK_TEST_BUDGET_SECS)).await;
    (StatusCode::OK, Json(json!({"owner":owner,"results":results,
        "skipped_disabled":skipped_disabled}))).into_response()
}


const BACKUP_KEEP: usize = 7;

// ---------- Backup database ----------
fn backups_dir_for(db_path: &str) -> std::path::PathBuf {
    let parent = std::path::Path::new(db_path).parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf()).unwrap_or_else(|| std::path::PathBuf::from("."));
    parent.join("backups")
}
fn valid_backup_name(name: &str) -> bool {
    (name.starts_with("backup-") || name.starts_with("pre-restore-") || name.starts_with("pre-encryption") || name.starts_with("pre-migrate-decrypt") || name.starts_with("pre-v010-cleanup"))
        && name.ends_with(".sqlite")
        && (20..=80).contains(&name.len())
        && !name.contains("..")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}
fn backup_name(prefix: &str) -> String {
    let now = now_secs();
    let sod = now.rem_euclid(86400);
    format!("{}-{}-{:02}{:02}{:02}-{}.sqlite", prefix,
        day_string(now).replace('-', ""), sod / 3600, (sod % 3600) / 60, sod % 60,
        rand_base62(6).to_lowercase())
}
/// Daftar backup valid, terbaru dulu: (nama, ukuran, created_at epoch).
fn list_backup_entries(dir: &std::path::Path) -> Vec<(String, u64, i64)> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_backup_name(&name) { continue; }
            let Ok(md) = std::fs::symlink_metadata(entry.path()) else { continue };
            if !md.is_file() || md.file_type().is_symlink() { continue; }
            let created = md.modified().ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64).unwrap_or(0);
            out.push((name, md.len(), created));
        }
    }
    out.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
    out
}
fn backups_json(dir: &std::path::Path) -> Vec<Value> {
    list_backup_entries(dir).into_iter()
        .map(|(name, size, created)| json!({"name":name,"size":size,"created_at":created}))
        .collect()
}
fn rotate_backups(dir: &std::path::Path, keep: usize, protect: &[&str]) {
    let mut kept = 0usize;
    for (name, _, _) in list_backup_entries(dir) {
        // Backup pengaman migrasi/cleanup tidak pernah dirotasi keluar
        // dan tidak memakan jatah keep backup biasa: itu satu-satunya
        // salinan keadaan sebelum perubahan destruktif sekali jalan.
        if name.starts_with("pre-migrate-decrypt")
            || name.starts_with("pre-v010-cleanup") { continue; }
        if protect.contains(&name.as_str()) { continue; }
        if kept < keep { kept += 1; continue; }
        let _ = std::fs::remove_file(dir.join(&name));
    }
}
fn ensure_backup_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("gagal membuat folder backup: {}", e))?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)); }
    Ok(())
}
fn chmod_600(path: &std::path::Path) {
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)); }
}
/// VACUUM INTO dari koneksi yang sedang dikunci pemanggil: salinan konsisten
/// walau WAL aktif, tanpa menyalin file yang sedang ditulis.
fn create_backup_locked(db: &Connection, db_path: &str, prefix: &str) -> Result<Value, String> {
    let dir = backups_dir_for(db_path);
    ensure_backup_dir(&dir)?;
    for _ in 0..10 {
        let name = backup_name(prefix);
        let path = dir.join(&name);
        if path.exists() { continue; }
        let path_str = path.to_string_lossy().into_owned();
        match db.execute("VACUUM INTO ?1", params![path_str]) {
            Ok(_) => {
                chmod_600(&path);
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                return Ok(json!({"name":name,"size":size,"created_at":now_secs()}));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(format!("gagal membuat backup: {}", e));
            }
        }
    }
    Err("gagal membuat nama backup unik".into())
}
fn create_backup(st: &Shared, prefix: &str, rotate: bool) -> Result<Value, String> {
    let db = lock_db(&st);
    let db_path = db.path().map(|p| p.to_string())
        .ok_or("database tanpa file, backup tidak tersedia")?;
    let v = create_backup_locked(&db, &db_path, prefix)?;
    if rotate { rotate_backups(&backups_dir_for(&db_path), BACKUP_KEEP, &[]); }
    Ok(v)
}
/// Backup otomatis: buat bila belum ada atau yang terakhir lebih dari 24 jam.
fn maybe_auto_backup(st: &Shared) {
    let due = {
        let db = lock_db(&st);
        match db.path() {
            Some(p) => {
                let entries = list_backup_entries(&backups_dir_for(p));
                entries.first().map(|(_, _, created)| now_secs() - created > 24 * 3600)
                    .unwrap_or(true)
            }
            None => false,
        }
    };
    if due {
        match create_backup(st, "backup", true) {
            Ok(v) => term_log(format!("[backup] otomatis dibuat {}", v["name"].as_str().unwrap_or(""))),
            Err(e) => eprintln!("[backup] otomatis gagal: {}", e),
        }
    }
}
async fn api_backups_list(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let db_path = { let db = lock_db(&st); db.path().map(|p| p.to_string()) };
    match db_path {
        Some(p) => (StatusCode::OK, Json(json!({"backups":backups_json(&backups_dir_for(&p)),
            "keep":BACKUP_KEEP}))).into_response(),
        None => (StatusCode::OK, Json(json!({"backups":[],"keep":BACKUP_KEEP}))).into_response(),
    }
}
async fn api_backups_create(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    match create_backup(&st, "backup", true) {
        Ok(v) => {
            let db_path = { let db = lock_db(&st); db.path().map(|p| p.to_string()).unwrap_or_default() };
            (StatusCode::OK, Json(json!({"ok":true,"backup":v,
                "backups":backups_json(&backups_dir_for(&db_path)),"keep":BACKUP_KEEP}))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,"error":e}))).into_response(),
    }
}
#[derive(Deserialize)]
struct RestoreBody { name: String }
fn validate_backup_file(path: &std::path::Path) -> Result<(), String> {
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("backup tidak bisa dibuka: {}", e))?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("backup rusak: {}", e))?;
    if integrity != "ok" { return Err(format!("backup rusak: integrity_check {}", integrity)); }
    for (table, column) in [("kv", "k"), ("pool_keys", "api_key"), ("custom_providers", "prefix")] {
        let n: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{}') WHERE name='{}'", table, column),
            [], |r| r.get(0)).unwrap_or(0);
        if n == 0 { return Err(format!("backup bukan database nekorouter: tabel {} tidak lengkap", table)); }
    }
    Ok(())
}
/// Restore langsung tanpa restart: validasi file, backup pengaman keadaan
/// sekarang, tukar file di bawah lock DB, buka ulang + migrasi init_db.
/// API key lokal yang sedang dipakai dipertahankan supaya dashboard tidak
/// terkunci oleh key lama dari backup.
fn restore_backup(st: &Shared, name: &str) -> Result<Value, (StatusCode, String)> {
    let _op = encryption_op_lock();
    if !valid_backup_name(name) {
        return Err((StatusCode::BAD_REQUEST, "nama backup tidak valid".into()));
    }
    let mut db = lock_db(&st);
    let db_path = db.path().map(|p| p.to_string())
        .ok_or((StatusCode::INTERNAL_SERVER_ERROR, "database tanpa file".to_string()))?;
    let dir = backups_dir_for(&db_path);
    let target = dir.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(md) if md.is_file() && !md.file_type().is_symlink() => {}
        _ => return Err((StatusCode::NOT_FOUND, "backup tidak ditemukan".into())),
    }
    validate_backup_file(&target).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let safety = create_backup_locked(&db, &db_path, "pre-restore")
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let safety_name = safety["name"].as_str().unwrap_or("").to_string();
    let tmp = std::path::PathBuf::from(format!("{}.restore-tmp-{}", db_path, rand_base62(8)));
    if let Err(e) = std::fs::copy(&target, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err((StatusCode::INTERNAL_SERVER_ERROR,
            format!("gagal menyalin backup: {} (pengaman: {})", e, safety_name)));
    }
    chmod_600(&tmp);
    // Tutup koneksi file lama, buang WAL/SHM basi, tukar file, buka ulang.
    *db = Connection::open_in_memory()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", db_path, suffix));
    }
    if let Err(e) = std::fs::rename(&tmp, &db_path) {
        let _ = std::fs::remove_file(&tmp);
        // Coba pulihkan dari backup pengaman supaya server tidak kosong.
        let _ = std::fs::copy(dir.join(&safety_name), &db_path);
        let conn = init_db(&db_path);
        kv_set(&conn, "local_api_key", &st.local_key);
        *db = conn;
        return Err((StatusCode::INTERNAL_SERVER_ERROR,
            format!("gagal menukar file database: {}, keadaan lama dipulihkan dari {}", e, safety_name)));
    }
    chmod_600(std::path::Path::new(&db_path));
    let conn = init_db(&db_path);
    kv_set(&conn, "local_api_key", &st.local_key);
    *db = conn;
    drop(db);
    invalidate_caches(st);
    rotate_backups(&dir, BACKUP_KEEP, &[name, safety_name.as_str()]);
    Ok(json!({"ok":true,"restored":name,"safety_backup":safety_name,
        "restart_required":false,"backups":backups_json(&dir),"keep":BACKUP_KEEP}))
}
async fn api_backups_restore(State(st): State<Shared>, headers: HeaderMap, Json(b): Json<RestoreBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    // Restore itu VACUUM/copy/init_db blocking dan bisa menunggu
    // operation lock migrasi: jangan blokir worker async.
    let name = b.name.trim().to_string();
    let joined = tokio::task::spawn_blocking(move || restore_backup(&st, &name)).await;
    let result = match joined {
        Ok(r) => r,
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR,
            format!("restore gagal dijalankan: {}", e))),
    };
    match result {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err((status, e)) => (status, Json(json!({"ok":false,"error":e}))).into_response(),
    }
}

// ---------- Pencarian global ----------
#[derive(Deserialize)]
struct SearchQuery { #[serde(default)] q: String }
fn search_score(fields: &[&str], q: &str) -> Option<i64> {
    let mut best: Option<i64> = None;
    for f in fields {
        let f = f.to_lowercase();
        let s = if f == q { 0 } else if f.starts_with(q) { 1 }
            else if f.split(|c: char| !c.is_alphanumeric()).any(|w| w.starts_with(q)) { 2 }
            else if f.contains(q) { 3 } else { continue };
        best = Some(best.map(|b| b.min(s)).unwrap_or(s));
    }
    best
}
async fn api_search(State(st): State<Shared>, headers: HeaderMap,
                    axum::extract::Query(params): axum::extract::Query<SearchQuery>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let q_raw: String = params.q.trim().chars().take(100).collect();
    let q = q_raw.to_lowercase();
    if q.is_empty() {
        return (StatusCode::OK, Json(json!({"q":q_raw,"results":[]}))).into_response();
    }
    // (skor, urutan kategori, hasil)
    let mut scored: Vec<(i64, i64, Value)> = Vec::new();
    let mut seen_models: std::collections::HashSet<String> = Default::default();
    for m in active_models(&st) {
        let id = m["id"].as_str().unwrap_or("").to_string();
        let provider = m["provider"].as_str().unwrap_or("").to_string();
        if id.is_empty() || !seen_models.insert(id.clone()) { continue; }
        if let Some(s) = search_score(&[&id, &provider], &q) {
            scored.push((s, 1, json!({"type":"model","title":id,
                "subtitle":provider,"tab":"model","id":id})));
        }
    }
    for cp in list_custom(&st) {
        let models_join = cp.models.join(" ");
        if let Some(s) = search_score(&[&cp.name, &cp.prefix, &cp.base_url, &models_join], &q) {
            scored.push((s, 4, json!({"type":"custom","title":cp.name,
                "subtitle":format!("{} • {}", cp.prefix, cp.base_url),
                "tab":"custom","id":cp.id,"prefix":cp.prefix})));
        }
        for model in &cp.models {
            let id = format!("{}/{}", cp.prefix, model);
            if seen_models.contains(&id) { continue; }
            if let Some(s) = search_score(&[&id, model, &cp.name], &q) {
                seen_models.insert(id.clone());
                scored.push((s, 1, json!({"type":"model","title":id,
                    "subtitle":cp.name,"tab":"model","id":id})));
            }
        }
    }
    for c in list_combos(&st) {
        let members_join = c.members.join(" ");
        if let Some(s) = search_score(&[&c.name, &members_join], &q) {
            scored.push((s, 3, json!({"type":"combo","title":c.name,
                "subtitle":c.members.join(", "),"tab":"combo","id":c.id})));
        }
    }
    // Pool key: cari label dan pemilik saja, API key tidak pernah dicari
    // (menghindari oracle tebakan key) dan hanya tampil tersamar.
    let pool_rows: Vec<(i64, String, String, String)> = {
        let db = lock_db(&st);
        let mut rows = Vec::new();
        if let Ok(mut stmt) = db.prepare("SELECT id,owner,label,api_key FROM pool_keys ORDER BY owner,priority,id") {
            if let Ok(it) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?,
                r.get::<_, String>(2)?, r.get::<_, String>(3)?))) {
                rows = it.filter_map(|r| r.ok()).collect();
            }
        }
        rows
    };
    for (id, owner, label, api_key) in pool_rows {
        let owner = canonical_pool_owner(&owner);
        if custom_owner_id(&owner).is_none() { continue; }
        let display = owner_display(&st, &owner);
        if let Some(s) = search_score(&[&label, &owner, &display], &q) {
            scored.push((s, 2, json!({"type":"pool_key","title":label,
                "subtitle":format!("{} • {}", display, mask_key(&dec_value(&api_key))),
                "tab":"pool","id":id,"owner":owner})));
        }
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1))
        .then_with(|| a.2["title"].as_str().unwrap_or("").cmp(b.2["title"].as_str().unwrap_or(""))));
    let mut per_type: HashMap<String, usize> = HashMap::new();
    let mut results: Vec<Value> = Vec::new();
    for (_, _, v) in scored {
        let t = v["type"].as_str().unwrap_or("").to_string();
        let n = per_type.entry(t).or_insert(0);
        if *n >= 10 { continue; }
        *n += 1;
        results.push(v);
        if results.len() >= 30 { break; }
    }
    (StatusCode::OK, Json(json!({"q":q_raw,"results":results}))).into_response()
}

// ---------- Pool priority reorder ----------
#[derive(Deserialize)]
struct MoveBody { direction: String }
async fn api_pool_move(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>,
                       Json(b): Json<MoveBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if !matches!(b.direction.as_str(), "up" | "down") {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"direction harus up atau down"}))).into_response();
    }
    let db = lock_db(&st);
    let owner: String = match db.query_row("SELECT owner FROM pool_keys WHERE id=?1",
        params![id], |r| r.get::<_, String>(0)) {
        Ok(o) => canonical_pool_owner(&o),
        Err(_) => return (StatusCode::NOT_FOUND, Json(json!({"ok":false,
            "error":"Key pool tidak ditemukan"}))).into_response(),
    };
    let ids: Vec<i64> = pool_keys_for(&db, &owner)
        .iter().map(|k| k.id).collect();
    let mut ids = ids;
    let pos = ids.iter().position(|x| *x == id).unwrap_or(0);
    let target = if b.direction == "up" { pos.checked_sub(1) }
        else if pos + 1 < ids.len() { Some(pos + 1) } else { None };
    let moved = target.is_some();
    if let Some(t) = target { ids.swap(pos, t); }
    // Normalisasi prioritas owner ini ke 0,10,20,... sesuai urutan akhir:
    // tukar prioritas mentah gagal bila dua key prioritasnya sama.
    // Urutan relatif key lain tidak berubah.
    if moved {
        match db.unchecked_transaction() {
            Ok(tx) => {
                for (i, kid) in ids.iter().enumerate() {
                    let _ = tx.execute("UPDATE pool_keys SET priority=?2, owner=?3 WHERE id=?1",
                        params![kid, (i as i64) * 10, owner]);
                }
                if let Err(e) = tx.commit() {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,
                        "error":e.to_string()}))).into_response();
                }
            }
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"ok":false,
                "error":e.to_string()}))).into_response(),
        }
    }
    let priority = ids.iter().position(|x| *x == id).map(|i| (i as i64) * 10).unwrap_or(0);
    (StatusCode::OK, Json(json!({"ok":true,"id":id,"owner":owner,
        "direction":b.direction,"moved":moved,"priority":priority,"order":ids}))).into_response()
}

// ---------- Status migrasi dekripsi database lama ----------
async fn api_encryption_status(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let needed = encryption_locked(&st);
    (StatusCode::OK, Json(json!({"enabled":needed,"locked":needed,
        "encryption_locked":needed,"migration_needed":needed,
        "available":needed,
        "mode":if needed {"argon2id-chacha20poly1305-v1"} else {"none"},
        "warning":if needed {
            "Database lama masih terenkripsi. Masukkan password lama sekali untuk dekripsi permanen ke plaintext."
        } else { "" },
        "protected_by":["bind loopback","API key lokal","permission file 0600","backup rotasi"]}))).into_response()
}

// ---------- Dashboard API ----------
async fn api_status(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let total: i64 = { let db = lock_db(&st);
        db.query_row("SELECT COUNT(*) FROM usage", [], |r| r.get(0)).unwrap_or(0) };
    let models = active_models(&st);
    let models_active = models.iter().filter(|m| m["status"] == "aktif").count();
    let models_resting = models.iter().filter(|m| m["status"] == "istirahat").count();
    let groups = pool_groups(&st);
    let customs = list_custom(&st);
    // Pool menipis hanya untuk owner chat relevan dengan key enabled:
    // key semua nonaktif tidak memicu alert.
    let owner_relevant = |owner: &str| -> bool {
        if let Some(cid) = custom_owner_id(owner) {
            return customs.iter().any(|c| c.id == cid && c.enabled);
        }
        false
    };
    let pool_thin: Vec<Value> = groups.iter()
        .filter(|g| g["enabled"].as_u64().unwrap_or(0) > 0
            && g["healthy"].as_u64().unwrap_or(0) <= 1
            && owner_relevant(g["owner"].as_str().unwrap_or("")))
        .map(|g| json!({"owner":g["owner"],"name":g["name"],"healthy":g["healthy"],
            "enabled":g["enabled"],"total":g["total"]}))
        .collect();
    let pool_summary = json!({
        "owners": groups.len(),
        "total_keys": groups.iter().map(|g| g["total"].as_u64().unwrap_or(0)).sum::<u64>(),
        "enabled_keys": groups.iter().map(|g| g["enabled"].as_u64().unwrap_or(0)).sum::<u64>(),
        "disabled_keys": groups.iter().map(|g| g["disabled"].as_u64().unwrap_or(0)).sum::<u64>(),
        "resting_keys": groups.iter().map(|g| g["resting"].as_u64().unwrap_or(0)).sum::<u64>(),
        "healthy_keys": groups.iter().map(|g| g["healthy"].as_u64().unwrap_or(0)).sum::<u64>()});
    // Kuota habis/menipis, dedup per id notifikasi (bukan judul), dan
    // bisa didismiss dengan id/fingerprint yang sama seperti alerts.
    let mut seen_quota: std::collections::HashSet<String> = Default::default();
    let quota_warnings: Vec<Value> = quota_items(&st).into_iter()
        .filter(|i| i["warning"].as_bool().unwrap_or(false))
        .filter_map(|i| {
            let remaining = i["remaining"].as_f64();
            let empty = remaining.map(|r| r <= 0.0).unwrap_or(false);
            let level = if empty { "empty" } else { "low" };
            let id = format!("quota:{}:{}", i["owner"].as_str().unwrap_or(""), i["key_id"]);
            if !seen_quota.insert(id.clone()) { return None; }
            Some(json!({"id":id,
                "fingerprint":format!("{}:{}", level, if empty { 0 } else { 1 }),
                "alert_level":if empty { "critical" } else { "warning" },
                "owner":i["owner"],"name":i["name"],"label":i["label"],"key_id":i["key_id"],
                "remaining":i["remaining"],"unit":i["unit"],"percent_used":i["percent_used"],
                "checked_at":i["checked_at"],"level":level}))
        }).collect();
    let mut alerts: Vec<Value> = Vec::new();
    for g in &pool_thin {
        let healthy = g["healthy"].as_u64().unwrap_or(0);
        alerts.push(json!({"id":format!("pool_thin:{}", g["owner"].as_str().unwrap_or("")),
            "fingerprint":format!("{}/{}", healthy, g["enabled"]),
            "level": if healthy == 0 { "critical" } else { "warning" },
            "type":"pool_thin","tab":"pool","owner":g["owner"],
            "title": format!("Pool {} menipis", g["name"].as_str().unwrap_or("")),
            "message": format!("{} dari {} key enabled sehat", healthy, g["enabled"])}));
    }
    for q in &quota_warnings {
        let empty = q["level"] == "empty";
        alerts.push(json!({"id":q["id"],"fingerprint":q["fingerprint"],
            "level": q["alert_level"],
            "type": if empty { "quota_empty" } else { "quota_low" },
            "tab":"quota","owner":q["owner"],
            "title": format!("Kuota {} {}", q["name"].as_str().unwrap_or(""),
                if empty { "habis" } else { "menipis" }),
            "message": format!("Key {} sisa {} {}", q["label"].as_str().unwrap_or(""),
                q["remaining"].as_f64().map(|r| r.to_string()).unwrap_or_else(|| "?".into()),
                q["unit"].as_str().unwrap_or(""))}));
    }
    // Dedup per id, lalu saring yang sudah didismiss (fingerprint sama;
    // kritis boleh muncul lagi setelah 6 jam). quota_warnings memakai
    // saringan yang sama supaya dismiss benar-benar menghilangkan.
    let dedup = |items: Vec<Value>| -> Vec<Value> {
        let mut seen: std::collections::HashSet<String> = Default::default();
        items.into_iter().filter(|a| {
            seen.insert(a["id"].as_str().unwrap_or("").to_string())
        }).collect()
    };
    let alerts = dedup(alerts);
    let (alerts, quota_warnings): (Vec<Value>, Vec<Value>) = {
        let db = lock_db(&st);
        let dismissed = |a: &Value, level_key: &str| -> bool {
            let id = a["id"].as_str().unwrap_or("");
            match db.query_row("SELECT fingerprint, dismissed_at FROM dismissed_alerts WHERE id=?1",
                params![id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) {
                Ok((fp, at)) => {
                    if fp != a["fingerprint"].as_str().unwrap_or("") { return false; }
                    !(a[level_key] == "critical" && now_secs() - at > 6 * 3600)
                }
                Err(_) => false,
            }
        };
        (alerts.into_iter().filter(|a| !dismissed(a, "level")).collect(),
         quota_warnings.into_iter().filter(|a| !dismissed(a, "alert_level")).collect())
    };
    let backups_info = {
        let db = lock_db(&st);
        match db.path() {
            Some(path) => {
                let entries = list_backup_entries(&backups_dir_for(path));
                json!({"count":entries.len(),
                    "last_backup_at":entries.first().map(|(_, _, c)| *c),
                    "keep":BACKUP_KEEP})
            }
            None => json!({"count":0,"last_backup_at":Value::Null,"keep":BACKUP_KEEP}),
        }
    };
    let (providers_resting, custom_active, custom_total) = {
        let db = lock_db(&st);
        let mut resting = 0usize;
        let mut c_active = 0usize;
        for cp in &customs {
            if !cp.enabled { continue; }
            let owner = format!("custom:{}", cp.id);
            let (enabled, healthy, _) = pool_health_db(&db, &owner);
            let total_keys: i64 = db.query_row(
                "SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
                params![owner], |r| r.get(0)).unwrap_or(0);
            if total_keys == 0 || healthy > 0 { c_active += 1; }
            else if enabled > 0 { resting += 1; }
        }
        (resting, c_active, customs.len())
    };
    (StatusCode::OK, Json(json!({"version":VERSION,"uptime_secs":st.started.elapsed().as_secs(),
        "pool_thin": pool_thin, "pool_summary": pool_summary,
        "quota_warnings": quota_warnings, "alerts": alerts,
        "backups": backups_info,
        "encryption_locked": encryption_locked(&st),
        "migration_needed": encryption_locked(&st),
        "encryption": {"enabled": encryption_locked(&st), "locked": encryption_locked(&st),
            "encryption_locked": encryption_locked(&st),
            "migration_needed": encryption_locked(&st),
            "mode": if encryption_locked(&st) { "argon2id-chacha20poly1305-v1" } else { "none" }},
        "custom_providers_active": custom_active,
        "custom_providers_resting": providers_resting,
        "custom_providers_total": custom_total,
        "models_active": models_active,
        "models_resting": models_resting,
        "models_total": models.len(),
        "combos_total": list_combos(&st).len(), "requests_total": total}))).into_response()
}

fn validate_custom(name: &str, prefix: &str, base_url: &str) -> Result<(), String> {
    if name.trim().is_empty() || name.chars().count() > 120 { return Err("nama kosong atau terlalu panjang".into()); }
    let p = prefix.trim();
    if p.is_empty() || p.chars().count() > 40
        || !p.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        || !p.chars().next().map(|c| c.is_ascii_alphanumeric()).unwrap_or(false) {
        return Err("prefix harus huruf kecil, angka, strip, atau underscore".into());
    }
    validate_base_url(base_url)
}
fn validate_custom_full(st: &Shared, name: &str, prefix: &str, base_url: &str, format: &str,
                        models: &[String], headers: &HashMap<String, String>,
                        exclude_id: Option<i64>) -> Result<(), String> {
    validate_custom(name, prefix, base_url)?;
    // Prefix custom tidak boleh menabrak nama combo, prefix custom
    // lain, atau nama model telanjang: ekspansi combo/provider-only
    // dan lookup model telanjang jadi ambigu bila bertabrakan.
    {
        let lower = prefix.trim().to_ascii_lowercase();
        if lower == "custom" {
            return Err("Prefix custom dicadangkan untuk bentuk custom:id, pilih prefix lain".into());
        }
        if list_combos(st).iter().any(|c| c.name.to_ascii_lowercase() == lower) {
            return Err(format!(
                "Prefix {} bertabrakan dengan nama combo, pilih prefix lain", prefix));
        }
        if list_custom(st).iter().any(|c| Some(c.id) != exclude_id
            && c.prefix.to_ascii_lowercase() == lower) {
            return Err(format!(
                "Prefix {} sudah dipakai custom provider lain, pilih prefix lain", prefix));
        }
        let collides_model = list_custom(st).iter()
                .filter(|c| Some(c.id) != exclude_id)
                .any(|c| c.models.iter()
                    .any(|m| m.to_ascii_lowercase() == lower))
            || models.iter().any(|m| m.trim().to_ascii_lowercase() == lower);
        if collides_model {
            return Err(format!(
                "Prefix {} bertabrakan dengan nama model, pilih prefix lain", prefix));
        }
    }
    if !matches!(format, "openai" | "anthropic" | "gemini" | "ollama") {
        return Err("format custom harus openai, anthropic, gemini, atau ollama".into());
    }
    if models.len() > 500 || models.iter().any(|m| m.trim().is_empty() || m.chars().count() > 200) {
        return Err("daftar model custom tidak valid".into());
    }
    if headers.len() > 64 {
        return Err("header custom terlalu banyak (maks 64)".into());
    }
    let mut seen_headers = std::collections::HashSet::new();
    for (k, v) in headers {
        if !valid_header_name(k) || !valid_header_value(v)
            || v.chars().count() > 8192 {
            return Err(format!("header custom tidak valid: {}", k));
        }
        if !seen_headers.insert(k.to_ascii_lowercase()) {
            return Err(format!("header custom duplikat: {}", k));
        }
    }
    Ok(())
}
fn clean_models(models: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    models.iter().map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty() && seen.insert(m.clone())).collect()
}

#[derive(Deserialize)]
struct CustomBody {
    name: String, prefix: String, base_url: String,
    #[serde(default)] api_key: String,
    #[serde(default = "def_format")] format: String,
    #[serde(default)] models: Vec<String>,
    #[serde(default)] headers: HashMap<String, String>,
    #[serde(default = "def_true")] enabled: bool,
}
async fn api_list_custom(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let customs = list_custom(&st);
    let db = lock_db(&st);
    let out: Vec<Value> = customs.iter().map(|c| {
        let accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
            params![format!("custom:{}", c.id)], |r| r.get(0)).unwrap_or(0);
        let enabled_accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND enabled=1",
            params![format!("custom:{}", c.id)], |r| r.get(0)).unwrap_or(0);
        json!({"id":c.id,"name":c.name,"prefix":c.prefix,"base_url":c.base_url,"format":c.format,
            "models":c.models,"headers":redact_headers(&c.headers),"enabled":c.enabled,
            "has_key":accounts > 0,"accounts":accounts,"enabled_accounts":enabled_accounts})
    }).collect();
    (StatusCode::OK, Json(Value::Array(out))).into_response()
}
async fn api_add_custom(State(st): State<Shared>, headers: HeaderMap, Json(b): Json<CustomBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if let Err(e) = validate_custom_full(&st, &b.name, &b.prefix, &b.base_url, &b.format, &b.models, &b.headers, None) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response();
    }
    if !b.api_key.trim().is_empty()
        && strip_bearer_prefix(b.api_key.trim()).is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"API key kosong (Bearer saja bukan key)"}))).into_response();
    }
    let models = clean_models(&b.models);
    let db = lock_db(&st);
    // Custom + pool key disimpan dalam satu transaksi atomik.
    if let Err(e) = db.execute_batch("BEGIN IMMEDIATE") {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("transaksi gagal dimulai: {}", e)}))).into_response();
    }
    let inserted = db.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES(?1,?2,?3,'',?4,?5,?6,?7)",
        params![b.name.trim(), b.prefix.trim(), b.base_url.trim(), b.format,
                serde_json::to_string(&models).unwrap(), enc_value(&serde_json::to_string(&b.headers).unwrap()), b.enabled as i64]);
    let cid = match inserted {
        Ok(_) => db.last_insert_rowid(),
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::BAD_REQUEST, Json(json!({"error":format!("Gagal menyimpan custom provider (prefix mungkin sudah dipakai): {}", e)}))).into_response();
        }
    };
    if !b.api_key.trim().is_empty() {
        if let Err(e) = pool_insert(&db, &format!("custom:{}", cid), b.name.trim(), None, b.api_key.trim(), 0, 0) {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menyimpan API key custom, custom tidak disimpan: {}", e)}))).into_response();
        }
    }
    if let Err(e) = db.execute_batch("COMMIT") {
        let _ = db.execute_batch("ROLLBACK");
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menyimpan custom provider: {}", e)}))).into_response();
    }
    let accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
        params![format!("custom:{}", cid)], |r| r.get(0)).unwrap_or(0);
    let enabled_accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND enabled=1",
        params![format!("custom:{}", cid)], |r| r.get(0)).unwrap_or(0);
    drop(db); invalidate_caches(&st);
    (StatusCode::OK, Json(json!({"ok":true,"id":cid,"has_key":accounts > 0,"accounts":accounts,
        "enabled_accounts":enabled_accounts}))).into_response()
}
async fn api_update_custom(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>, Json(b): Json<CustomBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if let Err(e) = validate_custom_full(&st, &b.name, &b.prefix, &b.base_url, &b.format, &b.models, &b.headers, Some(id)) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response();
    }
    if !b.api_key.trim().is_empty()
        && strip_bearer_prefix(b.api_key.trim()).is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"API key kosong (Bearer saja bukan key)"}))).into_response();
    }
    let models = clean_models(&b.models);
    let db = lock_db(&st);
    let old: Option<(String, String)> = db.query_row(
        "SELECT base_url, headers FROM custom_providers WHERE id=?1", params![id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.unwrap_or_default()))).ok();
    let Some((old_base_url, old_headers_raw)) = old else {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"Custom provider tidak ditemukan"}))).into_response();
    };
    let old_headers: HashMap<String, String> =
        serde_json::from_str(&dec_value(&old_headers_raw)).unwrap_or_default();
    // Header sensitif kosong/placeholder hanya dipertahankan bila
    // origin tidak berubah; ke host baru header lama tidak ikut.
    let keep_sensitive = same_origin(&old_base_url, &b.base_url);
    let mut headers = b.headers.clone();
    for (k, v) in headers.iter_mut() {
        if keep_sensitive && is_sensitive_header(k) && is_header_placeholder(v) {
            // Placeholder dicocokkan case-insensitive: "authorization"
            // di body menemukan "Authorization" tersimpan.
            if let Some(old) = header_ci(&old_headers, k) { *v = old.clone(); }
        }
    }
    headers.retain(|k, v| !(is_sensitive_header(k) && is_header_placeholder(v)));
    if !keep_sensitive {
        // Origin baru: header sensitif yang nilainya sama persis
        // dengan nilai lama (ikut terbawa dari form) dibuang, bukan
        // diteruskan ke host baru. Nilai sensitif yang benar-benar
        // baru dan eksplisit di body tetap disimpan.
        headers.retain(|k, v| !(is_sensitive_header(k)
            && header_ci(&old_headers, k).map(|old| old == v).unwrap_or(false)));
    }
    // Satu header per nama case-insensitive, nilai non-placeholder menang.
    {
        let mut seen: HashMap<String, String> = HashMap::new();
        headers.retain(|k, v| {
            let lk = k.to_ascii_lowercase();
            match seen.get(&lk) {
                None => { seen.insert(lk, v.clone()); true }
                Some(prev) => is_header_placeholder(prev) && !is_header_placeholder(v),
            }
        });
    }
    if let Err(e) = db.execute_batch("BEGIN IMMEDIATE") {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("transaksi gagal dimulai: {}", e)}))).into_response();
    }
    let updated = db.execute("UPDATE custom_providers SET name=?1,prefix=?2,base_url=?3,api_key='',format=?4,models=?5,headers=?6,enabled=?7 WHERE id=?8",
        params![b.name.trim(), b.prefix.trim(), b.base_url.trim(), b.format,
                serde_json::to_string(&models).unwrap(), enc_value(&serde_json::to_string(&headers).unwrap()), b.enabled as i64, id]);
    match updated {
        Ok(0) => {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::NOT_FOUND, Json(json!({"error":"Custom provider tidak ditemukan"}))).into_response();
        }
        Ok(_) => {}
        Err(e) => {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::BAD_REQUEST, Json(json!({"error":format!("Gagal memperbarui (prefix mungkin sudah dipakai): {}", e)}))).into_response();
        }
    }
    // Ganti key benar-benar mengganti: key pool lama lain
    // dinonaktifkan, hanya key baru yang enabled. Bukan menambah.
    // Ganti origin TANPA key baru: semua key lama dinonaktifkan
    // supaya kredensial host lama tidak terkirim ke host baru;
    // user mengaktifkan lagi / mengisi key baru secara eksplisit.
    let mut key_replaced = false;
    let mut disabled_old_keys = 0i64;
    let owner = format!("custom:{}", id);
    if !b.api_key.trim().is_empty() {
        let new_key = strip_bearer_prefix(b.api_key.trim());
        let pool = pool_keys_for(&db, &owner);
        let existing = pool.iter().find(|k| k.api_key == new_key);
        let existing_id = existing.map(|k| k.id);
        let was_enabled = existing.map(|k| k.enabled).unwrap_or(false);
        let other_enabled = pool.iter()
            .filter(|k| k.enabled && Some(k.id) != existing_id).count() as i64;
        match db.execute("UPDATE pool_keys SET enabled=0 WHERE owner=?1 AND enabled=1", params![owner]) {
            Ok(_) => disabled_old_keys = other_enabled,
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menonaktifkan key lama, perubahan dibatalkan: {}", e)}))).into_response();
            }
        }
        let key_result = match existing_id {
            Some(kid) => db.execute(
                "UPDATE pool_keys SET enabled=1, cooldown_until=0, fail_count=0, last_error='' WHERE id=?1",
                params![kid]).map(|_| kid).map_err(|e| e.to_string()),
            None => pool_insert(&db, &owner, b.name.trim(), None, &new_key, 0, 0),
        };
        if let Err(e) = key_result {
            let _ = db.execute_batch("ROLLBACK");
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menyimpan API key custom, perubahan dibatalkan: {}", e)}))).into_response();
        }
        // Akurat: key sama yang sudah satu-satunya enabled bukan
        // penggantian; key baru / key lama nonaktif yang diaktifkan
        // menggantikan key enabled lain adalah penggantian.
        key_replaced = !(was_enabled && other_enabled == 0);
    } else if !keep_sensitive {
        match db.execute("UPDATE pool_keys SET enabled=0 WHERE owner=?1 AND enabled=1", params![owner]) {
            Ok(n) => disabled_old_keys = n as i64,
            Err(e) => {
                let _ = db.execute_batch("ROLLBACK");
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menonaktifkan key lama, perubahan dibatalkan: {}", e)}))).into_response();
            }
        }
    }
    if let Err(e) = db.execute_batch("COMMIT") {
        let _ = db.execute_batch("ROLLBACK");
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":format!("Gagal menyimpan custom provider: {}", e)}))).into_response();
    }
    let accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
        params![format!("custom:{}", id)], |r| r.get(0)).unwrap_or(0);
    let enabled_accounts: i64 = db.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND enabled=1",
        params![format!("custom:{}", id)], |r| r.get(0)).unwrap_or(0);
    drop(db); invalidate_caches(&st);
    (StatusCode::OK, Json(json!({"ok":true,"id":id,"has_key":accounts > 0,"accounts":accounts,
        "enabled_accounts":enabled_accounts,
        "key_replaced":key_replaced,"disabled_old_keys":disabled_old_keys}))).into_response()
}
async fn api_del_custom(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match db.execute("DELETE FROM custom_providers WHERE id=?1", params![id]) {
        Ok(0) => (StatusCode::NOT_FOUND, Json(json!({"error":"Custom provider tidak ditemukan"}))).into_response(),
        Ok(_) => {
            let owner = format!("custom:{}", id);
            delete_owner_pool_db(&db, &owner);
            let _ = db.execute("DELETE FROM pool_settings WHERE owner=?1", params![owner]);
            drop(db); invalidate_caches(&st);
            (StatusCode::OK, Json(json!({"ok":true}))).into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}

/// Normalisasi Base URL custom ke endpoint daftar model umum per format.
/// Menerima bentuk yang biasa ditempel user: host saja, .../v1,
/// .../v1/models, .../v1/chat/completions, .../v1/messages,
/// .../v1beta, .../v1beta/models.
fn models_url(base_url: &str, format: &str) -> String {
    // Query base (mis. ?beta=true di /v1/messages Anthropic) dipisah
    // dulu supaya suffix path dikenali, lalu ditempel lagi di akhir
    // sesudah /models, bukan di tengah URL.
    let (path_part, query) = match base_url.trim().split_once('?') {
        Some((p, q)) if !q.trim().is_empty() => (p, Some(q.trim().to_string())),
        Some((p, _)) => (p, None),
        None => (base_url.trim(), None),
    };
    let mut base = path_part.trim_end_matches('/').to_string();
    for suffix in ["/chat/completions", "/responses", "/messages"] {
        if let Some(b) = base.strip_suffix(suffix) { base = b.trim_end_matches('/').to_string(); }
    }
    let url = match format {
        "ollama" => {
            // Ollama native: daftar model di /api/tags, bukan /v1/models.
            let base = base.strip_suffix("/api/chat").unwrap_or(&base).trim_end_matches('/');
            if base.ends_with("/api/tags") { base.to_string() }
            else if let Some(b) = base.strip_suffix("/api") { format!("{}/api/tags", b.trim_end_matches('/')) }
            else if let Some(b) = base.strip_suffix("/v1") { format!("{}/api/tags", b.trim_end_matches('/')) }
            else { format!("{}/api/tags", base) }
        }
        "gemini" => {
            if base.ends_with("/v1beta/models") || base.ends_with("/models") { base }
            else if base.ends_with("/v1beta") { format!("{}/models", base) }
            else if let Some(b) = base.strip_suffix("/v1") { format!("{}/v1beta/models", b.trim_end_matches('/')) }
            else { format!("{}/v1beta/models", base) }
        }
        "anthropic" => {
            if base.ends_with("/models") { base }
            else if base.ends_with("/v1") { format!("{}/models", base) }
            else { format!("{}/v1/models", base) }
        }
        _ => {
            if base.ends_with("/models") { base }
            else if base.ends_with("/v1") { format!("{}/models", base) }
            else { format!("{}/v1/models", base) }
        }
    };
    match query {
        Some(q) => format!("{}?{}", url, q),
        None => url,
    }
}
/// Parse daftar model dari respons upstream: OpenAI/Anthropic data[].id,
/// Gemini models[].name, atau array polos berisi id/nama.
fn parse_model_list(parsed: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |s: &str, out: &mut Vec<String>| {
        let id = s.trim().strip_prefix("models/").unwrap_or(s.trim()).to_string();
        if !id.is_empty() && !out.contains(&id) { out.push(id); }
    };
    if let Some(arr) = parsed.get("data").and_then(|d| d.as_array()) {
        for m in arr {
            if let Some(id) = m.get("id").and_then(|i| i.as_str()) { push(id, &mut out); }
            else if let Some(id) = m.as_str() { push(id, &mut out); }
        }
    }
    if out.is_empty() {
        if let Some(arr) = parsed.get("models").and_then(|d| d.as_array()) {
            for m in arr {
                if let Some(id) = m.get("name").and_then(|i| i.as_str())
                    .or_else(|| m.get("model").and_then(|i| i.as_str()))
                    .or_else(|| m.get("id").and_then(|i| i.as_str())) { push(id, &mut out); }
                else if let Some(id) = m.as_str() { push(id, &mut out); }
            }
        }
    }
    if out.is_empty() {
        if let Some(arr) = parsed.as_array() {
            for m in arr {
                if let Some(id) = m.get("id").and_then(|i| i.as_str())
                    .or_else(|| m.get("name").and_then(|i| i.as_str())) { push(id, &mut out); }
                else if let Some(id) = m.as_str() { push(id, &mut out); }
            }
        }
    }
    out
}

#[derive(Deserialize)]
struct TestBody { base_url: String, #[serde(default)] api_key: String,
    #[serde(default = "def_format")] format: String,
    #[serde(default)] headers: HashMap<String, String>,
    #[serde(default)] custom_id: Option<i64> }
async fn api_test_custom(State(st): State<Shared>, headers: HeaderMap, Json(mut b): Json<TestBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    // Konsisten dengan tes pool: selama database lama terkunci, jangan
    // tes memakai kredensial tersimpan yang masih ciphertext (terbaca
    // kosong) dan menyesatkan user seolah key-nya yang salah.
    if let Some(r) = locked_write_guard(&st) { return r; }
    // Edit custom tanpa key baru: key/header tersimpan HANYA dipakai
    // bila origin Base URL tes sama dengan origin tersimpan. Ke host
    // baru hanya kredensial eksplisit di body tes yang dikirim.
    if let Some(cid) = b.custom_id {
        if let Some(cp) = list_custom(&st).into_iter().find(|c| c.id == cid)
            .filter(|cp| !same_origin(&cp.base_url, &b.base_url)) {
            // Tes ke origin baru: header sensitif bernilai sama dengan
            // tersimpan (terbawa form) tidak dikirim ke host baru.
            b.headers.retain(|k, v| !(is_sensitive_header(k)
                && header_ci(&cp.headers, k).map(|old| old == v).unwrap_or(false)));
            if !b.api_key.trim().is_empty() {
                let db = lock_db(&st);
                let stored: Vec<String> = pool_keys_for(&db, &format!("custom:{}", cid))
                    .into_iter().map(|k| k.api_key).collect();
                if stored.iter().any(|k| k == strip_bearer_prefix(b.api_key.trim()).as_str()) {
                    b.api_key = String::new();
                }
            }
        }
        if let Some(cp) = list_custom(&st).into_iter().find(|c| c.id == cid)
            .filter(|cp| same_origin(&cp.base_url, &b.base_url)) {
            if b.api_key.trim().is_empty() {
                let db = lock_db(&st);
                b.api_key = db.query_row(
                    "SELECT api_key FROM pool_keys WHERE owner=?1 AND enabled=1 ORDER BY priority, id LIMIT 1",
                    params![format!("custom:{}", cid)], |r| r.get::<_, String>(0)).map(|k| dec_value(&k)).unwrap_or_default();
            }
            for (k, v) in cp.headers {
                let cur = header_ci(&b.headers, &k).cloned().unwrap_or_default();
                if is_header_placeholder(&cur) {
                    // Buang varian case lain supaya tidak dobel terkirim.
                    b.headers.retain(|hk, _| !hk.eq_ignore_ascii_case(&k));
                    b.headers.insert(k, v);
                }
            }
        }
    }
    if let Err(e) = validate_custom("tes", "tes060", &b.base_url) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response();
    }
    let url = models_url(&b.base_url, &b.format);
    let mut req = st.client.get(&url).timeout(std::time::Duration::from_secs(15));
    for (k, v) in &b.headers {
        let lk = k.to_ascii_lowercase();
        if matches!(lk.as_str(), "host" | "content-length" | "connection") { continue; }
        if !valid_header_name(k) || !valid_header_value(v) {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":format!(
                "header custom tidak valid: {}", k)}))).into_response();
        }
        if is_header_placeholder(v) && is_sensitive_header(k) { continue; }
        req = req.header(k, v);
    }
    if !b.api_key.trim().is_empty() {
        req = match b.format.as_str() {
            "anthropic" => req.header("x-api-key", b.api_key.trim()).header("anthropic-version", "2023-06-01"),
            "gemini" => req.header("x-goog-api-key", b.api_key.trim()),
            _ => req.header(header::AUTHORIZATION, format!("Bearer {}", b.api_key.trim())),
        };
    }
    match req.send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let bytes = read_body_limited(resp, 2 * 1024 * 1024).await.unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let parsed: Value = serde_json::from_str(&text).unwrap_or(json!({}));
            let models = parse_model_list(&parsed);
            (StatusCode::OK, Json(json!({"ok":(200..300).contains(&status),"status":status,"models":models,"url":url,
                "error": if (200..300).contains(&status) { Value::Null } else { json!(redact_secrets(&text.chars().take(300).collect::<String>())) }}))).into_response()
        }
        Err(e) => (StatusCode::OK, Json(json!({"ok":false,"models":[],"url":url,"error":redact_secrets(&e.to_string())}))).into_response(),
    }
}

#[derive(Deserialize)]
struct ComboBody {
    name: String,
    // Kontrak kanonis members; models alias kompatibilitas dashboard lama.
    #[serde(default)] members: Vec<String>,
    #[serde(default)] models: Vec<String>,
    #[serde(default = "def_strategy")] strategy: String,
    #[serde(default)] confirm_overwrite: bool,
}
fn combo_reaches(st: &Shared, from: &str, target: &str, seen: &mut Vec<String>) -> bool {
    if combo_name_eq(from, target) { return true; }
    if seen.iter().any(|n| combo_name_eq(n, from)) { return false; }
    seen.push(from.to_string());
    let combos = list_combos(st);
    let found = find_combo(&combos, from)
        .map(|c| c.members.iter().any(|m| combo_reaches(st, m, target, seen)))
        .unwrap_or(false);
    seen.pop();
    found
}
fn validate_combo(st: &Shared, name: &str, members: &[String], strategy: &str) -> Result<Vec<String>, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 80 || name.contains('/') || name.chars().any(char::is_whitespace) {
        return Err("nama combo harus satu kata tanpa garis miring".into());
    }
    if !matches!(strategy, "fallback" | "round_robin" | "random") {
        return Err("strategi combo harus fallback, round_robin, atau random".into());
    }
    // Nama combo tidak boleh menimpa prefix custom atau nama
    // model telanjang: ekspansi combo dicek lebih dulu, jadi combo
    // bernama "openai"/"gpt-4o" akan membajak request provider/model
    // itu. Combo lama yang sudah terlanjur bernama begitu tetap bisa
    // dihapus, hanya pembuatan/penimpaan baru yang ditolak di sini
    // bila namanya bertabrakan dan belum ada combo itu.
    {
        let existing_combo = find_combo(&list_combos(st), name).is_some();
        if !existing_combo {
            let lower = name.to_ascii_lowercase();
            let collides_prefix = list_custom(st).iter().any(|c|
                    c.prefix.to_ascii_lowercase() == lower);
            if collides_prefix {
                return Err(format!(
                    "nama combo {} bertabrakan dengan prefix custom, pilih nama lain", name));
            }
            let collides_model = list_custom(st).iter()
                    .any(|c| c.models.iter().any(|m| combo_name_eq(m, name)));
            if collides_model {
                return Err(format!(
                    "nama combo {} bertabrakan dengan nama model, pilih nama lain", name));
            }
        }
    }
    if members.iter().any(|m| m.trim().is_empty()) {
        return Err("model anggota combo tidak boleh kosong".into());
    }
    let members = clean_models(members);
    if members.is_empty() || members.len() > 20 { return Err("model combo harus 1 sampai 20".into()); }
    let combos = list_combos(st);
    for m in &members {
        if combo_name_eq(m, name) { return Err("combo tidak boleh berisi dirinya sendiri".into()); }
        // Member boleh combo sah lain, asal tidak membentuk siklus.
        if find_combo(&combos, m).is_some() {
            if combo_reaches(st, m, name, &mut Vec::new()) {
                return Err(format!("combo {} membentuk siklus ke {}", m, name));
            }
            continue;
        }
        let Some((prefix, model)) = m.split_once('/') else {
            return Err(format!("model combo {} tidak dikenal, pakai format prefix/model atau nama combo", m));
        };
        if prefix.trim().is_empty() || model.trim().is_empty() {
            return Err(format!("model combo {} tidak valid, prefix dan model wajib non-kosong", m));
        }
        if let Some(cp) = list_custom(st).iter().find(|c| c.prefix == prefix) {
            // Sama dengan request langsung: custom nonaktif atau model
            // di luar katalog custom tidak boleh jadi member combo.
            if !cp.enabled {
                return Err(format!("custom provider {} nonaktif, tidak bisa jadi model anggota combo", prefix));
            }
            if !cp.models.is_empty() && !cp.models.iter().any(|x| x == model) {
                return Err(format!("model combo {} tidak ada di katalog custom {}. Model aktif: {}",
                    m, cp.name,
                    cp.models.iter().map(|x| format!("{}/{}", prefix, x)).collect::<Vec<_>>().join(", ")));
            }
            continue;
        }
        return Err(format!("model combo {} tidak dikenal, pakai format prefix/model custom", m));
    }
    Ok(members)
}
async fn api_list_combos(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    (StatusCode::OK, Json(json!(list_combos(&st)))).into_response()
}
async fn api_add_combo(State(st): State<Shared>, headers: HeaderMap, Json(b): Json<ComboBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let raw_members = if !b.members.is_empty() { &b.members } else { &b.models };
    let members = match validate_combo(&st, &b.name, raw_members, &b.strategy) {
        Ok(m) => m, Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error":e}))).into_response() };
    let name = b.name.trim().to_string();
    let db = lock_db(&st);
    // Unik case-insensitive: "foo" menimpa "Foo" yang sama
    // (409 tanpa konfirmasi), bukan combo kedua yang ambigu.
    let existing: Option<i64> = list_combos_db(&db).iter()
        .find(|c| combo_name_eq(&c.name, &name)).map(|c| c.id);
    if existing.is_some() && !b.confirm_overwrite {
        return (StatusCode::CONFLICT, Json(json!({"ok":false,
            "error":format!("Combo {} sudah ada dan perlu konfirmasi untuk menimpa.", name),
            "code":"combo_exists","confirm_required":true,"id":existing}))).into_response();
    }
    let result = if let Some(id) = existing {
        db.execute("UPDATE combos SET name=?4,members=?2,strategy=?3 WHERE id=?1",
            params![id, serde_json::to_string(&members).unwrap(), b.strategy, name])
            .map(|_| id)
    } else {
        db.execute("INSERT INTO combos(name,members,strategy) VALUES(?1,?2,?3)",
            params![name, serde_json::to_string(&members).unwrap(), b.strategy])
            .map(|_| db.last_insert_rowid())
    };
    match result {
        Ok(id) => { drop(db); invalidate_caches(&st);
            (StatusCode::OK, Json(json!({"ok":true,"id":id,"name":name,"members":members,
                "strategy":b.strategy,"overwritten":existing.is_some()}))).into_response() }
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn api_del_combo(State(st): State<Shared>, headers: HeaderMap, Path(id): Path<i64>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match db.execute("DELETE FROM combos WHERE id=?1", params![id]) {
        Ok(0) => (StatusCode::NOT_FOUND, Json(json!({"error":"Combo tidak ditemukan"}))).into_response(),
        Ok(_) => { drop(db); invalidate_caches(&st); (StatusCode::OK, Json(json!({"ok":true}))).into_response() }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}

async fn api_usage(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let db = lock_db(&st);
    let (total, tin, tout): (i64, i64, i64) = db.query_row(
        "SELECT COUNT(*), COALESCE(SUM(tokens_in),0), COALESCE(SUM(tokens_out),0) FROM usage", [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap_or((0, 0, 0));
    let mut by_provider = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT provider, COUNT(*), COALESCE(SUM(tokens_in+tokens_out),0) FROM usage GROUP BY provider ORDER BY COUNT(*) DESC") {
        if let Ok(rows) = stmt.query_map([], |r| Ok(json!({"provider":r.get::<_,String>(0)?,"requests":r.get::<_,i64>(1)?,"tokens":r.get::<_,i64>(2)?}))) {
            by_provider = rows.filter_map(|r| r.ok()).collect();
        }
    }
    let mut recent = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT ts,provider,model,status,latency_ms FROM usage ORDER BY id DESC LIMIT 50") {
        if let Ok(rows) = stmt.query_map([], |r| Ok(json!({"ts":r.get::<_,i64>(0)?,"provider":r.get::<_,String>(1)?,
            "model":r.get::<_,String>(2)?,"status":r.get::<_,i64>(3)?,"latency_ms":r.get::<_,i64>(4)?}))) {
            recent = rows.filter_map(|r| r.ok()).collect();
        }
    }
    (StatusCode::OK, Json(json!({"total_requests":total,"total_tokens_in":tin,"total_tokens_out":tout,
        "by_provider":by_provider,"recent":recent}))).into_response()
}

async fn api_get_settings(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    (StatusCode::OK, Json(json!(load_settings(&st)))).into_response()
}
async fn api_put_settings(State(st): State<Shared>, headers: HeaderMap, Json(s): Json<Settings>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    match db.execute("INSERT INTO kv(k,v) VALUES('settings',?1) ON CONFLICT(k) DO UPDATE SET v=?1",
        params![serde_json::to_string(&s).unwrap()]) {
        Ok(_) => { drop(db); *lock(&st.settings_cache) = Some(s); (StatusCode::OK, Json(json!({"ok":true}))).into_response() }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}

// ---------- Quota, gateway key, usage, health, log ----------
const DEFAULT_PRICING: &[(&str, &str, f64, f64)] = &[];
fn seed_pricing(conn: &Connection) {
    for (prov, model, i, o) in DEFAULT_PRICING {
        // Harga default yang pernah dihapus (tombstone) tidak bangkit.
        let tombstoned: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pricing_tombstones \
             WHERE lower(provider)=lower(?1) AND lower(model)=lower(?2)",
            params![prov, model], |r| r.get(0)).unwrap_or(0);
        if tombstoned > 0 { continue; }
        let _ = conn.execute("INSERT OR IGNORE INTO pricing(provider,model,input_usd_per_1m,output_usd_per_1m) VALUES(?1,?2,?3,?4)",
            params![prov, model, i, o]);
    }
}
/// Harga hanya dari provider yang sama persis: model bernama sama di
/// provider lain tidak dipakai (dulu fallback HashMap iter yang
/// hasilnya tidak deterministik antar-run).
/// Model pricing dinormalisasi case-insensitive: "GPT-4O" yang
/// disimpan user harus ketemu usage "gpt-4o" dan sebaliknya.
fn normalize_pricing_model(model: &str) -> String {
    model.trim().to_ascii_lowercase()
}
/// Satu-satunya lookup pricing: provider dan model dinormalisasi
/// case (trim + huruf kecil) di sisi pencari, sama seperti kunci
/// pricing_map yang ternormalisasi. Semua jalur (usage, analytics,
/// reservasi USD hardcap) wajib lewat sini; lookup mentah dengan
/// case target ("GPT-4O"/"OpenAI") meleset ke tarif default dan
/// reservasi USD jadi lebih kecil dari harga sebenarnya.
fn pricing_lookup(map: &HashMap<(String, String), (f64, f64)>,
                  provider: &str, model: &str) -> Option<(f64, f64)> {
    map.get(&(provider.trim().to_ascii_lowercase(),
              normalize_pricing_model(model))).copied()
}
fn pricing_known(map: &HashMap<(String, String), (f64, f64)>, provider: &str, model: &str) -> bool {
    pricing_lookup(map, provider, model).is_some()
}
fn idr_rate(db: &Connection) -> f64 {
    kv_get(db, "idr_rate").and_then(|v| v.parse::<f64>().ok())
        .filter(|r| r.is_finite() && *r > 0.0 && *r <= 10_000_000.0)
        .unwrap_or(16000.0)
}
/// Normalisasi nama provider pricing ke bentuk kanonis yang dipakai
/// usage/lookup: prefix bawaan -> provider_id, prefix custom ->
/// custom:id. Id bawaan dan custom:id tetap. Nama tak dikenal
/// dikembalikan apa adanya (harga provider masa depan tetap simpan).
fn normalize_pricing_provider_db(db: &Connection, raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() { return raw.to_string(); }
    // Bentuk custom:<id> tidak peka huruf dan nol di depan dibuang:
    // "CUSTOM:01", "Custom:1", "custom:01" semua -> "custom:1".
    if let Some((head, tail)) = raw.split_once(':') {
        if head.trim().eq_ignore_ascii_case("custom") {
            let tail = tail.trim();
            if let Ok(cid) = tail.parse::<i64>() {
                if cid > 0 { return format!("custom:{}", cid); }
            }
            // Bentuk custom:<prefix> juga dinormalisasi ke custom:id.
            if let Ok(cid) = db.query_row(
                "SELECT id FROM custom_providers WHERE lower(prefix)=?1",
                params![tail.to_ascii_lowercase()], |r| r.get::<_, i64>(0)) {
                return format!("custom:{}", cid);
            }
            return raw.to_ascii_lowercase();
        }
    }
    // Custom dulu: prefix custom bisa sama dengan prefix bawaan lama.
    if let Ok(id) = db.query_row(
        "SELECT id FROM custom_providers WHERE lower(prefix)=?1",
        params![raw.to_ascii_lowercase()], |r| r.get::<_, i64>(0)) {
        return format!("custom:{}", id);
    }
    let lower = raw.to_ascii_lowercase();
    // Provider tak dikenal pun disimpan huruf kecil semua supaya
    // varian case tidak jadi baris pricing terpisah.
    lower
}
/// Hapus semua baris pricing/tombstone yang bentuk providernya
/// menormalisasi ke provider kanonis yang sama (alias case,
/// custom:01, prefix lama), kecuali bentuk kanonis itu sendiri
/// bila keep_canonical. Return jumlah terhapus.
fn delete_pricing_alias_rows(db: &Connection, table: &str,
                             canonical: &str, model: &str,
                             keep_canonical: bool) -> usize {
    // Model dicocokkan case-insensitive: hapus "GPT-4O" wajib
    // benar-benar menghapus baris "gpt-4o" (dan sebaliknya),
    // bukan melaporkan terhapus padahal barisnya tertinggal.
    let rows: Vec<(String, String)> = db.prepare(
        &format!("SELECT provider, model FROM {} \
                  WHERE lower(model)=lower(?1)", table))
        .and_then(|mut stmt| stmt.query_map(params![model], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }).map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default();
    let mut deleted = 0usize;
    for (prov, row_model) in rows {
        if keep_canonical && prov == canonical
            && row_model == normalize_pricing_model(model) { continue; }
        if normalize_pricing_provider_db(db, &prov) == canonical {
            if let Ok(n) = db.execute(
                &format!("DELETE FROM {} WHERE provider=?1 AND model=?2", table),
                params![prov, row_model]) {
                deleted += n;
            }
        }
    }
    deleted
}
/// Migrasi entri pricing/tombstone lama yang tersimpan memakai
/// prefix (UI lama memberi prefix custom dan teks "id atau prefix")
/// ke provider_id/custom:id. Bila bentuk kanonis sudah ada, entri
/// kanonis menang dan entri prefix lama dibuang.
fn migrate_pricing_providers(conn: &Connection) {
    for table in ["pricing", "pricing_tombstones"] {
        let rows: Vec<(String, String)> = conn.prepare(
            &format!("SELECT provider, model FROM {}", table))
            .and_then(|mut stmt| stmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            }).map(|rows| rows.filter_map(|r| r.ok()).collect()))
            .unwrap_or_default();
        for (prov, model) in rows {
            let normalized = normalize_pricing_provider_db(conn, &prov);
            let norm_model = normalize_pricing_model(&model);
            if normalized == prov && norm_model == model { continue; }
            let exists: i64 = conn.query_row(
                &format!("SELECT COUNT(*) FROM {} WHERE provider=?1 AND model=?2", table),
                params![normalized, norm_model], |r| r.get(0)).unwrap_or(0);
            if exists > 0 {
                let _ = conn.execute(
                    &format!("DELETE FROM {} WHERE provider=?1 AND model=?2", table),
                    params![prov, model]);
            } else {
                let _ = conn.execute(
                    &format!("UPDATE {} SET provider=?1, model=?2 \
                              WHERE provider=?3 AND model=?4", table),
                    params![normalized, norm_model, prov, model]);
            }
        }
    }
}
fn pricing_map(db: &Connection) -> HashMap<(String, String), (f64, f64)> {
    // Lookup menormalisasi juga: entri prefix lama (mis. restore
    // backup saat jalan) tetap ketemu. Entri kanonis persis menang
    // atas entri alias bila keduanya ada.
    let mut rows: Vec<(String, String, f64, f64)> = Vec::new();
    if let Ok(mut stmt) = db.prepare("SELECT provider,model,input_usd_per_1m,output_usd_per_1m FROM pricing") {
        if let Ok(rs) = stmt.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?,
            r.get::<_,f64>(2)?, r.get::<_,f64>(3)?))) {
            rows = rs.filter_map(|r| r.ok()).collect();
        }
    }
    let mut map = HashMap::new();
    for pass in 0..2 {
        for (prov, model, i, o) in &rows {
            let normalized = normalize_pricing_provider_db(db, prov);
            let norm_model = normalize_pricing_model(model);
            let exact = normalized == *prov && norm_model == *model;
            if (pass == 1) == exact {
                // Kunci provider huruf kecil semua: lookup
                // menormalisasi case
                // pencari, kunci wajib bentuk yang sama.
                map.insert((normalized.to_ascii_lowercase(), norm_model),
                           (*i, *o));
            }
        }
    }
    map
}
fn cost_from_map(map: &HashMap<(String, String), (f64, f64)>, provider: &str, model: &str,
                 tin: i64, tout: i64, default_unknown: bool) -> f64 {
    let row = pricing_lookup(map, provider, model);
    match row {
        Some((i, o)) => (tin as f64 * i + tout as f64 * o) / 1_000_000.0,
        // Untuk limit USD, model tak dikenal tidak boleh gratis: pakai
        // harga default konservatif 1 USD masuk dan 3 USD keluar per 1M.
        None if default_unknown => (tin as f64 * 1.0 + tout as f64 * 3.0) / 1_000_000.0,
        None => 0.0,
    }
}
fn flatten_prompt(body: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(msgs) = body["messages"].as_array() {
        for m in msgs {
            let role = m["role"].as_str().unwrap_or("user");
            let text = match &m["content"] {
                Value::String(s) => s.clone(),
                Value::Array(a) => a.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            };
            if !text.is_empty() { parts.push(format!("{}: {}", role, text)); }
        }
    }
    parts.join("\n\n")
}
#[cfg(test)]
fn cost_usd_for_limit(db: &Connection, provider: &str, model: &str, tin: i64, tout: i64) -> f64 {
    cost_from_map(&pricing_map(db), provider, model, tin, tout, true)
}
// SHA-256 dan HMAC manual, tanpa crate crypto tambahan.
fn sha256(data: &[u8]) -> [u8;32] {
    const K:[u32;64]=[0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2];
    let mut h:[u32;8]=[0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19];
    let mut msg=data.to_vec(); let bits=(data.len() as u64)*8; msg.push(0x80);
    while msg.len()%64!=56 { msg.push(0); } msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w=[0u32;64];
        for i in 0..16 { w[i]=u32::from_be_bytes([chunk[i*4],chunk[i*4+1],chunk[i*4+2],chunk[i*4+3]]); }
        for i in 16..64 { let s0=w[i-15].rotate_right(7)^w[i-15].rotate_right(18)^(w[i-15]>>3);
            let s1=w[i-2].rotate_right(17)^w[i-2].rotate_right(19)^(w[i-2]>>10);
            w[i]=w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1); }
        let (mut a,mut b,mut c,mut d,mut e,mut f,mut g,mut hh)=(h[0],h[1],h[2],h[3],h[4],h[5],h[6],h[7]);
        for i in 0..64 {
            let s1=e.rotate_right(6)^e.rotate_right(11)^e.rotate_right(25);
            let ch=(e&f)^((!e)&g); let t1=hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0=a.rotate_right(2)^a.rotate_right(13)^a.rotate_right(22);
            let maj=(a&b)^(a&c)^(b&c); let t2=s0.wrapping_add(maj);
            hh=g; g=f; f=e; e=d.wrapping_add(t1); d=c; c=b; b=a; a=t1.wrapping_add(t2);
        }
        h=[h[0].wrapping_add(a),h[1].wrapping_add(b),h[2].wrapping_add(c),h[3].wrapping_add(d),
           h[4].wrapping_add(e),h[5].wrapping_add(f),h[6].wrapping_add(g),h[7].wrapping_add(hh)];
    }
    let mut out=[0u8;32]; for i in 0..8 { out[i*4..i*4+4].copy_from_slice(&h[i].to_be_bytes()); } out
}
fn hex_bytes(b:&[u8])->String{ b.iter().map(|x|format!("{:02x}",x)).collect() }
fn hmac_sha256(key:&[u8], data:&[u8])->[u8;32]{
    let mut k=if key.len()>64 { sha256(key).to_vec() } else { key.to_vec() }; k.resize(64,0);
    let ipad:Vec<u8>=k.iter().map(|x|x^0x36).collect(); let opad:Vec<u8>=k.iter().map(|x|x^0x5c).collect();
    let mut inner=ipad; inner.extend_from_slice(data); let ih=sha256(&inner);
    let mut outer=opad; outer.extend_from_slice(&ih); sha256(&outer)
}
// ---------- Key gateway ----------
#[derive(Clone)]
struct GatewayKey { id:i64, name:String, enabled:bool, limit_tokens:i64, limit_usd:f64,
    period:String, expires_at:i64, allowed_models:Vec<String>, allowed_providers:Vec<String> }
fn gateway_from_row(r:&rusqlite::Row)->rusqlite::Result<GatewayKey>{
    Ok(GatewayKey{ id:r.get(0)?, name:r.get(1)?, enabled:r.get::<_,i64>(2)?!=0,
        limit_tokens:r.get(3)?, limit_usd:r.get(4)?, period:r.get(5)?, expires_at:r.get(6)?,
        allowed_models:serde_json::from_str(&r.get::<_,String>(7)?).unwrap_or_default(),
        allowed_providers:serde_json::from_str(&r.get::<_,String>(8)?).unwrap_or_default() })
}
fn normalized_period(period:&str)->Option<String>{
    match period.trim().to_ascii_lowercase().as_str() {
        "" | "total" | "all" | "lifetime" | "never" => Some("total".into()),
        "daily" => Some("daily".into()),
        "weekly" => Some("weekly".into()),
        "monthly" => Some("monthly".into()),
        _ => None,
    }
}
fn period_start(period:&str)->i64{
    let now=now_secs();
    match normalized_period(period).as_deref() {
        Some("daily")=>now-now.rem_euclid(86400),
        Some("weekly")=>now-7*86400,
        Some("total")=>0,
        _=>now-30*86400 }
}
fn gateway_usage(db:&Connection, id:i64, period:&str)->(i64,i64,f64){
    gateway_usage_cost(db, id, period, true)
}
fn gateway_usage_cost(db:&Connection, id:i64, period:&str, need_cost:bool)->(i64,i64,f64){
    let since=period_start(period);
    let (req,tokens):(i64,i64)=db.query_row(
        "SELECT COUNT(*),COALESCE(SUM(tokens_in+tokens_out),0) FROM usage WHERE gateway_key_id=?1 AND ts>=?2",
        params![id,since],|r|Ok((r.get(0)?,r.get(1)?))).unwrap_or((0,0));
    if !need_cost { return (req,tokens,0.0); }
    // Agregasi SQL per provider/model, pricing di-preload sekali.
    let map = pricing_map(db);
    let mut cost=0.0;
    if let Ok(mut stmt)=db.prepare(
        "SELECT provider,model,COALESCE(SUM(tokens_in),0),COALESCE(SUM(tokens_out),0)
         FROM usage WHERE gateway_key_id=?1 AND ts>=?2 GROUP BY provider,model"){
        if let Ok(rows)=stmt.query_map(params![id,since],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))){
            for (prov,model,tin,tout) in rows.filter_map(|r|r.ok()){
                cost+=cost_from_map(&map,&prov,&model,tin,tout,true);
            }
        }
    }
    (req,tokens,cost)
}
/// Kandidat nama leaf yang sama: "prefix/model", "id/model",
/// dan untuk custom "custom:id/model". Entry allowed boleh
/// memakai bentuk mana pun, hasilnya sama.
fn allowed_leaf_candidates(st:&Shared, model:&str)->Vec<String>{
    let model=model.trim().to_ascii_lowercase();
    let mut out=vec![model.clone()];
    if let Some((prefix, rest))=model.split_once('/') {
        if let Some(cid)=custom_owner_id(prefix) {
            if let Some(cp)=list_custom(st).iter().find(|c|c.id==cid) {
                out.push(format!("{}/{}", cp.prefix.to_ascii_lowercase(), rest));
                out.push(format!("custom:{}/{}", cid, rest));
            }
        } else if let Some(cp)=list_custom(st).iter()
            .find(|c|c.prefix.to_ascii_lowercase()==prefix) {
            out.push(format!("custom:{}/{}", cp.id, rest));
        }
    }
    out.sort(); out.dedup(); out
}
/// Entry allowed ternormalisasi: case bebas dan kepala
/// "custom:01" -> "custom:1" (termasuk "custom:01/*",
/// "custom:01*"), supaya semua ejaan dinilai sama.
fn normalize_allowed_entry(entry:&str)->String{
    let entry=entry.trim().to_ascii_lowercase();
    if let Some(rest)=entry.strip_prefix("custom:") {
        let digits: String=rest.chars()
            .take_while(|c|c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            if let Ok(cid)=digits.parse::<i64>() {
                if cid>0 {
                    return format!("custom:{}{}", cid,
                        &rest[digits.len()..]);
                }
            }
        }
    }
    entry
}
fn allowed_pattern_matches(pattern:&str, candidate:&str)->bool{
    pattern==candidate || pattern.strip_suffix('*')
        .map(|prefix|candidate.starts_with(prefix)).unwrap_or(false)
}
/// allowed_providers konsisten dengan allowed_models: entry
/// boleh prefix, id provider, "custom:id" (semua ejaan), pola
/// wildcard provider ("*", "oc*", "custom:*"), bentuk
/// "prefix/*"/"id/*"/"custom:id/*", atau model spesifik
/// "custom:id/model" yang hanya mengizinkan model itu.
fn provider_allowed(st:&Shared, allowed:&[String], model:&str)->bool{
    let prefix=model.split('/').next().unwrap_or("")
        .trim().to_ascii_lowercase();
    let mut provider_candidates=vec![prefix.clone()];
    if let Some(cid)=custom_owner_id(&prefix) {
        provider_candidates.push(format!("custom:{}", cid));
        if let Some(cp)=list_custom(st).iter().find(|c|c.id==cid) {
            provider_candidates.push(cp.prefix.to_ascii_lowercase());
        }
    } else if let Some(cp)=list_custom(st).iter()
        .find(|c|c.prefix.to_ascii_lowercase()==prefix) {
        provider_candidates.push(format!("custom:{}", cp.id));
    }
    let leaf_candidates=allowed_leaf_candidates(st, model);
    allowed.iter().any(|raw|{
        let entry=normalize_allowed_entry(raw);
        if entry.is_empty() { return false; }
        if entry.contains('/') {
            leaf_candidates.iter().any(|c|
                allowed_pattern_matches(&entry, c))
        } else {
            provider_candidates.iter().any(|c|
                allowed_pattern_matches(&entry, c))
        }
    })
}
/// Entry allowed_models yang mencakup SEMUA model provider ini
/// (untuk operasi provider search/voices dan passthrough):
/// "*", "prefix/*", "id/*", "custom:id/*", "prefix*",
/// "custom:id*", pola awalan lain yang mencakup "prefix/".
/// Model spesifik / sebagian ("prefix/m*") tidak mencakup.
fn allowed_entry_covers_provider(st:&Shared, entry:&str, model:&str)->bool{
    let entry=normalize_allowed_entry(entry);
    let Some(pattern)=entry.strip_suffix('*') else { return false };
    // Kandidat kepala leaf "prefix/", "id/", "custom:id/".
    let prefix=model.split('/').next().unwrap_or("");
    allowed_leaf_candidates(st, &format!("{}/", prefix))
        .iter().any(|c|c.starts_with(pattern))
}
/// Entry allowed_models menyentuh provider ini (wildcard
/// provider atau model spesifik di bawahnya), untuk tampilan
/// passthrough: "custom:id/model" sama seperti "prefix/model".
fn allowed_entry_touches_provider(st:&Shared, entry:&str, model:&str)->bool{
    if allowed_entry_covers_provider(st, entry, model) { return true; }
    let entry=normalize_allowed_entry(entry);
    let Some((head, rest))=entry.split_once('/') else { return false };
    if rest.is_empty() { return false; }
    let prefix=model.split('/').next().unwrap_or("");
    allowed_leaf_candidates(st, &format!("{}/x", prefix)).iter()
        .any(|c|{
            let cand_head=c.split('/').next().unwrap_or("");
            allowed_pattern_matches(head, cand_head)
        })
}
/// allowed_models exact: entry "oc" tidak lagi mengizinkan semua
/// model oc/* dan "oc/model" tidak mengizinkan "oc/model/sub".
/// Wildcard harus eksplisit: "*" semua model, "oc/*" semua model
/// provider oc, atau pola awalan lain yang diakhiri "*".
/// Case tidak peka, konsisten dengan allowed_providers dan
/// pricing: entry "OC/GPT-4O" mengizinkan leaf "oc/gpt-4o" dan
/// sebaliknya, termasuk pola wildcard-nya.
#[cfg(test)]
fn model_entry_allowed(allowed:&[String], model:&str)->bool{
    let model=model.trim().to_ascii_lowercase();
    allowed.iter().any(|m|{ let m=normalize_allowed_entry(m);
        !m.is_empty() && allowed_pattern_matches(&m, &model) })
}
/// allowed_models dengan resolusi provider: entry
/// "custom:id/model", "custom:01/*", "id/model", "id/*" dinilai
/// sama seperti "prefix/model" / "prefix/*".
fn model_entry_allowed_st(st:&Shared, allowed:&[String], model:&str)->bool{
    let candidates=allowed_leaf_candidates(st, model);
    allowed.iter().any(|m|{ let m=normalize_allowed_entry(m);
        !m.is_empty() && candidates.iter()
            .any(|c|allowed_pattern_matches(&m, c)) })
}
/// Model lolos restriksi gateway. Combo sah lolos bila ada member
/// (termasuk member combo bersarang) yang memenuhi kedua restriksi,
/// atau nama combo sendiri diizinkan dan ada member provider sah.
fn gateway_model_allowed(st:&Shared, allowed_models:&[String],
                         allowed_providers:&[String], model:&str)->bool{
    fn leaf_ok(st:&Shared, am:&[String], ap:&[String], leaf:&str, combo_named:bool)->bool{
        // Member legacy telanjang dinilai dari leaf kanonisnya
        // (allowed_models prefix/model dan allowed_providers
        // providernya), izin nama telanjangnya tetap diakui.
        let canonical = canonical_bare_leaf(st, leaf);
        let model_ok = combo_named || am.is_empty()
            || model_entry_allowed_st(st, am, leaf)
            || canonical.as_deref()
                .map(|c| model_entry_allowed_st(st, am, c)).unwrap_or(false);
        let provider_ok = ap.is_empty() || canonical.as_deref()
            .map(|c| provider_allowed(st, ap, c))
            .unwrap_or_else(|| provider_allowed(st, ap, leaf));
        model_ok && provider_ok
    }
    fn walk(st:&Shared, am:&[String], ap:&[String], model:&str,
            combo_named:bool, seen:&mut Vec<String>)->bool{
        let combos=list_combos(st);
        if let Some(combo)=find_combo(&combos,model) {
            if seen.iter().any(|n|combo_name_eq(n,model)) { return false; }
            seen.push(model.to_string());
            let named = combo_named || model_entry_allowed_st(st, am, model);
            let ok = combo.members.iter().any(|m| walk(st, am, ap, m, named, seen));
            seen.pop();
            return ok;
        }
        leaf_ok(st, am, ap, model, combo_named)
    }
    walk(st, allowed_models, allowed_providers, model, false, &mut Vec::new())
}
fn gateway_restrictions(st:&Shared, gw:i64)->Option<(Vec<String>,Vec<String>)>{
    if gw<=0 { return None; }
    let db=lock_db(&st);
    db.query_row("SELECT allowed_models,allowed_providers FROM gateway_keys WHERE id=?1",
        params![gw], |r| Ok((
            serde_json::from_str::<Vec<String>>(&r.get::<_,String>(0)?).unwrap_or_default(),
            serde_json::from_str::<Vec<String>>(&r.get::<_,String>(1)?).unwrap_or_default(),
        ))).ok()
}
fn filter_models_for_gateway(st:&Shared, gw:i64, data:Vec<Value>)->Vec<Value>{
    let Some((am,ap))=gateway_restrictions(st,gw) else { return data };
    if am.is_empty() && ap.is_empty() { return data; }
    // Status per model sebelum saringan, untuk status combo jujur
    // sesudah member terlarang dibuang.
    let status_by_id: HashMap<String, String> = data.iter().filter_map(|m| {
        Some((m.get("id")?.as_str()?.to_string(),
              m.get("status")?.as_str()?.to_string()))
    }).collect();
    fn allowed_leaves(st:&Shared, am:&[String], ap:&[String], model:&str,
                      combo_named:bool, seen:&mut Vec<String>, out:&mut Vec<String>) {
        let combos=list_combos(st);
        if let Some(combo)=find_combo(&combos,model) {
            if seen.iter().any(|n|combo_name_eq(n,model)) { return; }
            seen.push(model.to_string());
            let named=combo_named || model_entry_allowed_st(st, am, model);
            for m in &combo.members {
                allowed_leaves(st, am, ap, m, named, seen, out);
            }
            seen.pop();
            return;
        }
        let canonical = canonical_bare_leaf(st, model)
            .unwrap_or_else(|| model.to_string());
        let ok=(combo_named || am.is_empty()
            || model_entry_allowed_st(st, am, model)
            || model_entry_allowed_st(st, am, &canonical))
            && (ap.is_empty() || provider_allowed(st, ap, &canonical));
        if ok && !out.contains(&canonical) { out.push(canonical); }
    }
    let mut out=Vec::new();
    for mut m in data {
        let Some(id)=m.get("id").and_then(|i|i.as_str()).map(|x|x.to_string())
            else { continue };
        if m.get("source").and_then(|x|x.as_str())==Some("combo") {
            let mut leaves=Vec::new();
            allowed_leaves(st,&am,&ap,&id,false,&mut Vec::new(),&mut leaves);
            if leaves.is_empty() { continue; }
            // Members yang ditampilkan hanya yang boleh dipakai key ini.
            m["members"]=json!(leaves);
            let mut status: Option<&str>=None;
            for leaf in &leaves {
                match status_by_id.get(leaf).map(|x|x.as_str()) {
                    Some("aktif") => { status=Some("aktif"); break; }
                    Some("istirahat") => status=Some("istirahat"),
                    Some("nonaktif") if status.is_none() => status=Some("nonaktif"),
                    _ => {}
                }
            }
            if let Some(status)=status { m["status"]=json!(status); }
            out.push(m);
        } else if gateway_model_allowed(st,&am,&ap,&id) {
            out.push(m);
        }
    }
    out
}
/// Auth klien /v1 tanpa reservasi (daftar model dan sejenisnya).
fn gateway_auth(st:&Shared, headers:&HeaderMap, model:Option<&str>)->Result<i64,Response>{
    gateway_auth_inner(st, headers, model, 0, false, true, None, false).map(|(id,_)|id)
}
/// Auth plus reservasi limit untuk request yang mengonsumsi kuota.
/// Reservasi dilepas pemanggil sesudah request selesai, atau oleh
/// UsageRecorder untuk streaming passthrough.
fn gateway_auth_reserve(st:&Shared, headers:&HeaderMap, model:Option<&str>, est_tokens:i64)
    -> Result<(i64,(i64,f64)),Response>{
    gateway_auth_inner(st, headers, model, est_tokens.max(1), true, true,
        None, false)
}
/// Reservasi media: ekspansi target untuk harga sama persis
/// eksekusi media path itu (media_targets + saringan
/// unsupported), bukan ekspansi chat yang membuang provider
/// media non-chat/member combo media dari estimasi USD.
fn gateway_auth_reserve_media(st:&Shared, headers:&HeaderMap,
    model:&str, est_tokens:i64, path:&str)
    -> Result<(i64,(i64,f64)),Response>{
    gateway_auth_inner(st, headers, Some(model), est_tokens.max(1),
        true, true, Some(path), false)
}
/// Reservasi untuk operasi provider (voices/search provider saja)
/// yang restriksinya sudah dinilai sebagai operasi provider oleh
/// pemanggil, bukan sebagai model pertama provider itu. Model tetap
/// diteruskan untuk estimasi harga target.
fn gateway_auth_reserve_provider_op(st:&Shared, headers:&HeaderMap,
    model:&str, est_tokens:i64, path:&str)
    -> Result<(i64,(i64,f64)),Response>{
    gateway_auth_inner(st, headers, Some(model), est_tokens.max(1),
        true, false, Some(path), true)
}
fn release_gateway_reservation(st:&Shared, gw:i64, reservation:(i64,f64)){
    if gw<=0 || (reservation.0==0 && reservation.1==0.0) { return; }
    let mut map=lock(&st.gw_inflight);
    if let Some(e)=map.get_mut(&gw){
        e.0=(e.0-reservation.0).max(0);
        e.1=(e.1-reservation.1).max(0.0);
        if e.0==0 && e.1<=0.0 { map.remove(&gw); }
    }
}
fn gateway_auth_inner(st:&Shared, headers:&HeaderMap, model:Option<&str>, est_tokens:i64, reserve:bool, check_restriction:bool, media_path:Option<&str>, provider_op:bool)
    -> Result<(i64,(i64,f64)),Response>{
    let Some(given)=given_key(headers) else {
        log_console(st,"","",401,"auth gagal: key kosong");
        return Err(unauthorized());
    };
    let err=|status:StatusCode,msg:String,code:&str|->Response{
        (status,Json(json!({"error":{"message":msg,"type":"gateway_key_error","code":code}}))).into_response() };
    if ct_eq(&given,&st.local_key){
        if let Some(m)=model {
            if m.trim().is_empty() {
                return Err(err(StatusCode::BAD_REQUEST,"model wajib diisi".into(),"model_required"));
            }
        }
        return Ok((0,(0,0.0)));
    }
    if encryption_locked(st){ return Err(locked_response()); }
    let gk={
        let db=lock_db(&st);
        let mut found=None;
        if let Ok(mut stmt)=db.prepare("SELECT id,name,enabled,limit_tokens,limit_usd,period,expires_at,allowed_models,allowed_providers,api_key FROM gateway_keys"){
            if let Ok(rows)=stmt.query_map([],|r|Ok((gateway_from_row(r)?,r.get::<_,String>(9)?))){
                for (gk,key) in rows.filter_map(|r|r.ok()){
                    if ct_eq(&given,&dec_value(&key)){ found=Some(gk); }
                }
            }
        }
        found
    };
    let Some(gk)=gk else {
        // Bucket global loopback: key salah berbeda-beda tetap kena
        // 429 sesudah ambang kegagalan bersama.
        if !auth_rate_ok(st,"gateway"){
            return Err((StatusCode::TOO_MANY_REQUESTS,Json(json!({"error":{"message":"Terlalu banyak percobaan auth gagal, coba lagi sebentar","type":"auth_error","code":"auth_rate_limited"}}))).into_response());
        }
        auth_record(st,"gateway",false);
        log_console(st,"",model.unwrap_or(""),401,"auth gagal: key tidak dikenal");
        return Err(unauthorized());
    };
    // Key gateway dikenal (valid, pause, atau kedaluwarsa) tidak
    // mereset bucket kegagalan gateway dan tidak dihitung gagal.
    if !gk.enabled { return Err(err(StatusCode::FORBIDDEN,format!("Key gateway {} sedang pause",gk.name),"gateway_key_paused")); }
    if gk.expires_at>0 && gk.expires_at<=now_secs() {
        return Err(err(StatusCode::FORBIDDEN,format!("Key gateway {} sudah kedaluwarsa",gk.name),"gateway_key_expired")); }
    if let Some(model)=model {
        if model.trim().is_empty() {
            return Err(err(StatusCode::BAD_REQUEST,"model wajib diisi".into(),"model_required"));
        }
        if check_restriction && !gateway_model_allowed(st,&gk.allowed_models,&gk.allowed_providers,model) {
            return Err(err(StatusCode::FORBIDDEN,
                format!("Model {} tidak diizinkan untuk key gateway {}",model,gk.name),
                "model_not_allowed"));
        }
    }
    if !reserve { return Ok((gk.id,(0,0.0))); }
    // Cek limit dan reservasi atomik di bawah lock inflight.
    let (tokens,cost)={
        let db=lock_db(&st);
        let (_,tokens,cost)=gateway_usage_cost(&db,gk.id,&gk.period,gk.limit_usd>0.0);
        (tokens,cost)
    };
    let mut map=lock(&st.gw_inflight);
    let inflight=map.get(&gk.id).copied().unwrap_or((0,0.0));
    // Hard cap sejauh bisa: reservasi sebesar estimasi penuh dan
    // request ditolak bila estimasi melewati sisa limit, bukan
    // dibiarkan jalan lalu usage aktual menembus limit. Estimasi
    // token = prompt + max_tokens (default 4096); media 8192.
    if gk.limit_tokens>0 && tokens.saturating_add(inflight.0).saturating_add(est_tokens)>gk.limit_tokens {
        return Err(err(StatusCode::TOO_MANY_REQUESTS,format!(
            "Limit token key gateway {} tidak cukup untuk estimasi request ini ({} token) pada periode {}",
            gk.name, est_tokens, gk.period),"gateway_token_limit")); }
    // Estimasi USD: tarif terburuk di antara target yang boleh
    // dipakai (member combo terlarang tidak ikut), harga hanya
    // provider yang sama, tanpa harga default konservatif 3/1M.
    let est_usd=if gk.limit_usd>0.0 {
        let rate={
            let restrictions=if provider_op {
                // Sama seperti eksekusi operasi provider: saringan
                // target hanya allowed_providers.
                (Vec::new(), gk.allowed_providers.clone())
            } else {
                (gk.allowed_models.clone(), gk.allowed_providers.clone())
            };
            let model_name=model.unwrap_or("");
            // Ekspansi sebelum lock DB pricing (list_combos/
            // list_custom mengambil lock DB sendiri) dan sama
            // persis eksekusi: media memakai media_targets +
            // saringan unsupported/base/model path itu, chat
            // memakai ekspansi chat. Keduanya tanpa efek
            // samping round-robin/random.
            let targets=match media_path {
                Some(path)=>media_targets_pricing(
                    st, model_name, Some(&restrictions))
                    .into_iter().filter(|t|
                        media_unsupported_reason(t, path).is_none()
                        && validate_base_url(&t.base_url).is_ok()
                        && (!t.model.trim().is_empty()
                            || matches!(path, "search" | "audio/voices")))
                    .collect::<Vec<_>>(),
                None=>expand_targets_restricted_pricing(
                    st, model_name, Some(&restrictions)),
            };
            let db=lock_db(&st);
            let price_map=pricing_map(&db);
            let mut worst: Option<f64>=None;
            for t in &targets {
                // Lookup ternormalisasi case provider/model (dan
                // alias prefix/custom:01 dikanoniskan): target
                // "OpenAI/GPT-4O" wajib kena harga "openai/gpt-4o",
                // bukan jatuh ke tarif default 3/1M yang lebih
                // kecil dari harga sebenarnya.
                let provider=normalize_pricing_provider_db(&db,&t.provider_id);
                let r=pricing_lookup(&price_map,&provider,&t.model)
                    .map(|(i,o)|i.max(o)).unwrap_or(3.0);
                worst=Some(worst.map(|w:f64|w.max(r)).unwrap_or(r));
            }
            if worst.is_none() {
                let (prefix,name)=model_name.split_once('/')
                    .map(|(a,b)|(a.trim().to_string(),b.to_string()))
                    .unwrap_or_else(||(String::new(),model_name.to_string()));
                let provider_id=list_custom(st).iter()
                    .find(|c|c.prefix.eq_ignore_ascii_case(&prefix))
                    .map(|c|format!("custom:{}",c.id))
                    .unwrap_or_else(||prefix.clone());
                let provider=normalize_pricing_provider_db(&db,&provider_id);
                worst=Some(pricing_lookup(&price_map,&provider,&name)
                    .map(|(i,o)|i.max(o)).unwrap_or(3.0));
            }
            worst.unwrap_or(3.0)
        };
        (est_tokens as f64)*rate/1_000_000.0
    } else { 0.0 };
    if gk.limit_usd>0.0 && cost+inflight.1+est_usd>gk.limit_usd {
        return Err(err(StatusCode::TOO_MANY_REQUESTS,format!(
            "Limit biaya key gateway {} tidak cukup untuk estimasi request ini pada periode {}",
            gk.name, gk.period),"gateway_cost_limit")); }
    // Reservasi token selalu estimasi penuh walau limitnya hanya
    // USD: usage tanpa laporan upstream di-floor ke angka ini,
    // jadi biaya tercatat juga tidak mengecil dari reservasi.
    let reserve_tokens=est_tokens;
    let reserve_usd=if gk.limit_usd>0.0 { est_usd } else { 0.0 };
    let e=map.entry(gk.id).or_insert((0,0.0));
    e.0+=reserve_tokens; e.1+=reserve_usd;
    Ok((gk.id,(reserve_tokens,reserve_usd)))
}
fn gateway_key_json(db:&Connection, r:&rusqlite::Row)->rusqlite::Result<Value>{
    let id:i64=r.get(0)?; let raw_period:String=r.get(7)?;
    let period=normalized_period(&raw_period).unwrap_or_else(||"monthly".into());
    let (req,tokens,cost)=gateway_usage(db,id,&period);
    let enabled=r.get::<_,i64>(4)?!=0;
    let expires_at:i64=r.get(8)?;
    let expired=expires_at>0 && expires_at<=now_secs();
    let status=if expired { "kedaluwarsa" } else if !enabled { "nonaktif" } else { "aktif" };
    // Model usage tanpa harga ditandai, biaya used_usd estimasi.
    let unknown_pricing={
        let map=pricing_map(db);
        let since=period_start(&period);
        let mut n=0i64;
        if let Ok(mut stmt)=db.prepare(
            "SELECT provider,model,COUNT(*) FROM usage WHERE gateway_key_id=?1 AND ts>=?2 GROUP BY provider,model"){
            if let Ok(rows)=stmt.query_map(params![id,since],
                |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?))){
                for (prov,model,count) in rows.filter_map(|r|r.ok()){
                    if !pricing_known(&map,&prov,&model) { n+=count; }
                }
            }
        }
        n
    };
    Ok(json!({"id":id,"name":r.get::<_,String>(1)?,"note":r.get::<_,String>(2)?,
        "masked":mask_key(&dec_value(&r.get::<_,String>(3)?)),"enabled":enabled,
        "status":status,"expired":expired,
        "limit_tokens":r.get::<_,i64>(5)?,"limit_usd":r.get::<_,f64>(6)?,"period":period,
        "expires_at":expires_at,
        "unknown_pricing_requests":unknown_pricing,
        "cost_estimated":unknown_pricing>0,
        "allowed_models":serde_json::from_str::<Value>(&r.get::<_,String>(9)?).unwrap_or(json!([])),
        "allowed_providers":serde_json::from_str::<Value>(&r.get::<_,String>(10)?).unwrap_or(json!([])),
        "used_requests":req,"used_tokens":tokens,"used_usd":cost,
        "created_at":r.get::<_,i64>(11)?,"last_used_at":r.get::<_,i64>(12)?}))
}
const GW_COLS:&str="id,name,note,api_key,enabled,limit_tokens,limit_usd,period,expires_at,allowed_models,allowed_providers,created_at,last_used_at";
async fn api_gateway_keys(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    let db=lock_db(&st); let mut items=Vec::new();
    let ids:Vec<i64>={
        let mut out=Vec::new();
        if let Ok(mut stmt)=db.prepare("SELECT id FROM gateway_keys ORDER BY id"){
            if let Ok(rows)=stmt.query_map([],|r|r.get(0)){ out=rows.filter_map(|r|r.ok()).collect(); }
        } out };
    for id in ids {
        if let Ok(v)=db.query_row(&format!("SELECT {} FROM gateway_keys WHERE id=?1",GW_COLS),params![id],|r|gateway_key_json(&db,r)){ items.push(v); }
    }
    (StatusCode::OK,Json(json!({"items":items}))).into_response()
}
#[derive(Deserialize)]
struct GatewayBody{ name:String, #[serde(default)] note:String, #[serde(default)] limit_tokens:i64,
    #[serde(default)] limit_usd:f64, #[serde(default="def_period")] period:String,
    #[serde(default)] expires_at:i64, #[serde(default)] allowed_models:Vec<String>,
    #[serde(default)] allowed_providers:Vec<String>, #[serde(default="def_true")] enabled:bool }
fn def_period()->String{"monthly".into()}
fn validate_gateway(b:&GatewayBody)->Result<(),String>{
    if b.name.trim().is_empty() || b.name.chars().count()>120 { return Err("Nama key wajib diisi".into()); }
    if b.limit_tokens<0 { return Err("Limit token tidak boleh negatif".into()); }
    if b.limit_usd<0.0 || !b.limit_usd.is_finite() { return Err("Limit USD tidak boleh negatif".into()); }
    if normalized_period(&b.period).is_none() {
        return Err("Periode harus daily, weekly, monthly, total, atau kosong".into()); }
    if b.expires_at<0 { return Err("expires_at harus epoch detik atau 0".into()); }
    if b.allowed_models.len()>200 || b.allowed_providers.len()>200 {
        return Err("Daftar izin terlalu panjang".into()); }
    // Panjang tiap entri dibatasi juga, bukan hanya jumlahnya:
    // model/prefix/combo sah jauh di bawah batas ini.
    if b.allowed_models.iter().chain(b.allowed_providers.iter())
        .any(|e| e.trim().chars().count()>512
            || e.chars().any(|c| c.is_control() || is_bidi_control(c))) {
        return Err("Entri daftar izin terlalu panjang (maks 512 karakter)".into());
    }
    Ok(())
}
async fn api_gateway_create(State(st):State<Shared>,headers:HeaderMap,Json(b):Json<GatewayBody>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    if let Err(e)=validate_gateway(&b){return (StatusCode::BAD_REQUEST,Json(json!({"error":e}))).into_response();}
    let key=format!("sk-gw-{}",rand_base62(40));
    let db=lock_db(&st);
    match db.execute("INSERT INTO gateway_keys(name,note,api_key,enabled,limit_tokens,limit_usd,period,expires_at,allowed_models,allowed_providers,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![b.name.trim(),b.note,enc_value(&key),b.enabled as i64,b.limit_tokens,b.limit_usd,normalized_period(&b.period).unwrap_or_else(||"monthly".into()),b.expires_at,
            serde_json::to_string(&clean_models(&b.allowed_models)).unwrap(),
            serde_json::to_string(&clean_models(&b.allowed_providers)).unwrap(),now_secs()]){
        Ok(_)=>no_store_json(StatusCode::OK,json!({"ok":true,"id":db.last_insert_rowid(),"api_key":key,
            "enabled":b.enabled,
            "status":if b.expires_at>0 && b.expires_at<=now_secs() { "kedaluwarsa" }
                else if !b.enabled { "nonaktif" } else { "aktif" },
            "period":normalized_period(&b.period).unwrap_or_else(||"monthly".into())})),
        Err(e)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn api_gateway_update(State(st):State<Shared>,headers:HeaderMap,Path(id):Path<i64>,Json(b):Json<GatewayBody>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    if let Err(e)=validate_gateway(&b){return (StatusCode::BAD_REQUEST,Json(json!({"error":e}))).into_response();}
    let db=lock_db(&st);
    match db.execute("UPDATE gateway_keys SET name=?1,note=?2,enabled=?3,limit_tokens=?4,limit_usd=?5,period=?6,expires_at=?7,allowed_models=?8,allowed_providers=?9 WHERE id=?10",
        params![b.name.trim(),b.note,b.enabled as i64,b.limit_tokens,b.limit_usd,normalized_period(&b.period).unwrap_or_else(||"monthly".into()),b.expires_at,
            serde_json::to_string(&clean_models(&b.allowed_models)).unwrap(),
            serde_json::to_string(&clean_models(&b.allowed_providers)).unwrap(),id]){
        Ok(0)=>(StatusCode::NOT_FOUND,Json(json!({"error":"Key gateway tidak ditemukan"}))).into_response(),
        Ok(_)=>(StatusCode::OK,Json(json!({"ok":true}))).into_response(),
        Err(e)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn api_gateway_delete(State(st):State<Shared>,headers:HeaderMap,Path(id):Path<i64>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let db=lock_db(&st);
    match db.execute("DELETE FROM gateway_keys WHERE id=?1",params![id]){
        Ok(0)=>(StatusCode::NOT_FOUND,Json(json!({"error":"Key gateway tidak ditemukan"}))).into_response(),
        Ok(_)=>(StatusCode::OK,Json(json!({"ok":true}))).into_response(),
        Err(e)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response(),
    }
}
#[derive(Deserialize)] struct PauseBody{ enabled:bool }
async fn api_gateway_pause(State(st):State<Shared>,headers:HeaderMap,Path(id):Path<i64>,Json(b):Json<PauseBody>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let db=lock_db(&st);
    match db.execute("UPDATE gateway_keys SET enabled=?1 WHERE id=?2",params![b.enabled as i64,id]){
        Ok(0)=>(StatusCode::NOT_FOUND,Json(json!({"error":"Key gateway tidak ditemukan"}))).into_response(),
        Ok(_)=>(StatusCode::OK,Json(json!({"ok":true,"enabled":b.enabled}))).into_response(),
        Err(e)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn api_gateway_reveal(State(st):State<Shared>,headers:HeaderMap,Path(id):Path<i64>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let db=lock_db(&st);
    match db.query_row("SELECT api_key FROM gateway_keys WHERE id=?1",params![id],|r|r.get::<_,String>(0)){
        Ok(k)=>no_store_json(StatusCode::OK,json!({"api_key":dec_value(&k)})),
        Err(_)=>(StatusCode::NOT_FOUND,Json(json!({"error":"Key gateway tidak ditemukan"}))).into_response(),
    }
}

async fn refresh_quota(st:&Shared)->Vec<Value>{
    // Custom provider tidak punya layanan kuota bawaan: catat
    // statistik lokal saja, tidak ada kredensial dikirim ke mana pun.
    let jobs:Vec<(String,PoolKey)>={ let db=lock_db(&st);
        let mut owners=Vec::new();
        if let Ok(mut stmt)=db.prepare("SELECT DISTINCT owner FROM pool_keys WHERE enabled=1"){
            if let Ok(rows)=stmt.query_map([],|r|r.get::<_,String>(0)){
                for o in rows.filter_map(|r|r.ok()) {
                    let o=canonical_pool_owner(&o);
                    if custom_owner_id(&o).is_some() && !owners.contains(&o) { owners.push(o); }
                }
            }
        }
        let mut jobs=Vec::new();
        for owner in owners {
            for key in pool_keys_for(&db,&owner).into_iter().filter(|k|k.enabled){
                jobs.push((owner.clone(),key));
            }
        } jobs };
    let db=lock_db(&st);
    for (owner,key) in &jobs {
        let note="Custom provider tidak menyediakan layanan kuota, pakai statistik lokal";
        let _ = db.execute("INSERT INTO quota_cache(owner,key_id,label,available,source,limit_val,used_val,remaining_val,unit,reset_at,checked_at,note)
            VALUES(?1,?2,?3,0,?4,NULL,NULL,NULL,'',0,?5,?4)
            ON CONFLICT(owner,key_id) DO UPDATE SET label=?3,available=0,source=?4,limit_val=NULL,used_val=NULL,remaining_val=NULL,unit='',checked_at=?5,note=?4",
            params![owner,key.id,key.label,note,now_secs()]);
    }
    drop(db);
    quota_items(st)
}
fn quota_items(st:&Shared)->Vec<Value>{
    let mut items=Vec::new();
    { let db=lock_db(&st);
    // Hanya key yang masih ada dan enabled: kuota key nonaktif/terhapus
    // tidak memicu warning/alert. Label selalu label key saat ini.
    if let Ok(mut stmt)=db.prepare("SELECT q.owner,q.key_id,k.label,q.available,q.source,q.limit_val,q.used_val,q.remaining_val,q.unit,q.reset_at,q.checked_at,q.note FROM quota_cache q JOIN pool_keys k ON k.id=q.key_id WHERE k.enabled=1 ORDER BY q.owner,k.label"){
        if let Ok(rows)=stmt.query_map([],|r|{
            let limit:Option<f64>=r.get(5)?; let used:Option<f64>=r.get(6)?; let remaining:Option<f64>=r.get(7)?;
            let percent=match (limit,used){(Some(l),Some(u)) if l>0.0=>Some(u/l*100.0),_=>None};
            let warning=remaining.map(|rem|rem<=0.0).unwrap_or(false)||percent.map(|p|p>=90.0).unwrap_or(false);
            Ok(json!({"owner":r.get::<_,String>(0)?,"key_id":r.get::<_,i64>(1)?,"label":r.get::<_,String>(2)?,
                "name":r.get::<_,String>(0)?,"available":r.get::<_,i64>(3)?!=0,"source":r.get::<_,String>(4)?,
                "limit":limit,"used":used,"remaining":remaining,"unit":r.get::<_,String>(8)?,
                "percent_used":percent,"reset_at":r.get::<_,i64>(9)?,"checked_at":r.get::<_,i64>(10)?,
                "warning":warning,"enabled":true,"note":r.get::<_,String>(11)?}))
        }){ items=rows.filter_map(|r|r.ok()).collect(); }
    }; }
    // Lock DB sudah dilepas sebelum owner_display (yang membaca custom).
    for it in items.iter_mut(){
        if let Some(owner)=it.get("owner").and_then(|o|o.as_str()).map(|s|s.to_string()){
            let owner=canonical_pool_owner(&owner);
            it["owner"]=json!(owner);
            it["name"]=json!(owner_display(st,&owner));
        }
    }
    // Varian owner lama untuk key yang sama: satu baris saja.
    let mut seen=std::collections::HashSet::new();
    items.retain(|it| seen.insert(it["key_id"].as_i64().unwrap_or(0)));
    items
}
async fn api_quota(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    let items=quota_items(&st);
    let warnings:Vec<String>=items.iter().filter(|i|i["warning"].as_bool().unwrap_or(false))
        .map(|i|format!("Kuota {} ({}) menipis atau habis",i["name"].as_str().unwrap_or(""),i["label"].as_str().unwrap_or(""))).collect();
    (StatusCode::OK,Json(json!({"items":items,"warnings":warnings}))).into_response()
}
async fn api_quota_refresh(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let items=refresh_quota(&st).await;
    let warnings:Vec<String>=items.iter().filter(|i|i["warning"].as_bool().unwrap_or(false))
        .map(|i|format!("Kuota {} ({}) menipis atau habis",i["name"].as_str().unwrap_or(""),i["label"].as_str().unwrap_or(""))).collect();
    (StatusCode::OK,Json(json!({"items":items,"warnings":warnings}))).into_response()
}

// ---------- Usage analytics dan pricing ----------
async fn api_usage_analytics(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    let db=lock_db(&st);
    let rate=idr_rate(&db);
    // Agregasi di Rust supaya biaya per baris memakai tabel pricing.
    #[derive(Default)] struct Agg{requests:i64,tin:i64,tout:i64,errors:i64,cost:f64,unknown_pricing:i64}
    let mut by_day:std::collections::BTreeMap<String,Agg>=Default::default();
    let mut by_provider:HashMap<String,Agg>=Default::default();
    let mut by_model:HashMap<(String,String),Agg>=Default::default();
    let mut by_gw:HashMap<String,Agg>=Default::default();
    let gw_names:HashMap<i64,String>={ let mut m=HashMap::new();
        if let Ok(mut stmt)=db.prepare("SELECT id,name FROM gateway_keys"){
            if let Ok(rows)=stmt.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?))){
                for (id,name) in rows.filter_map(|r|r.ok()){m.insert(id,name);}
            } } m };
    let price_map=pricing_map(&db);
    let (mut total_req,mut total_in,mut total_out,mut total_cost)=(0i64,0i64,0i64,0f64);
    if let Ok(mut stmt)=db.prepare("SELECT ts,provider,model,status,tokens_in,tokens_out,COALESCE(gateway_key_id,0) FROM usage ORDER BY ts"){
        if let Ok(rows)=stmt.query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,
            r.get::<_,i64>(3)?,r.get::<_,i64>(4)?,r.get::<_,i64>(5)?,r.get::<_,i64>(6)?))){
            for (ts,prov,model,status,tin,tout,gw) in rows.filter_map(|r|r.ok()){
                let cost=cost_from_map(&price_map,&prov,&model,tin,tout,true);
                total_req+=1; total_in+=tin; total_out+=tout; total_cost+=cost;
                let err=if (200..300).contains(&status){0}else{1};
                let unknown = if pricing_known(&price_map,&prov,&model) { 0 } else { 1 };
                for agg in [by_day.entry(day_string(ts)).or_default(),
                            by_provider.entry(prov.clone()).or_default(),
                            by_model.entry((prov.clone(),model.clone())).or_default(),
                            by_gw.entry(if gw>0{gw_names.get(&gw).cloned().unwrap_or(format!("key {}",gw))}else{"key utama".into()}).or_default()] {
                    agg.requests+=1; agg.tin+=tin; agg.tout+=tout; agg.errors+=err; agg.cost+=cost;
                    agg.unknown_pricing+=unknown;
                }
            }
        }
    }
    let mut pricing=Vec::new();
    if let Ok(mut stmt)=db.prepare("SELECT provider,model,input_usd_per_1m,output_usd_per_1m FROM pricing ORDER BY provider,model"){
        if let Ok(rows)=stmt.query_map([],|r|Ok(json!({"provider":r.get::<_,String>(0)?,"model":r.get::<_,String>(1)?,
            "input_usd_per_1m":r.get::<_,f64>(2)?,"output_usd_per_1m":r.get::<_,f64>(3)?}))){
            pricing=rows.filter_map(|r|r.ok()).collect();
        }
    }
    let mut prov_list:Vec<Value>=by_provider.into_iter().map(|(provider,a)|json!({"provider":provider,"requests":a.requests,
        "tokens_in":a.tin,"tokens_out":a.tout,"errors":a.errors,"cost_usd":a.cost})).collect();
    prov_list.sort_by(|a,b|b["requests"].as_i64().cmp(&a["requests"].as_i64()));
    let unknown_pricing_requests: i64 = by_model.values().map(|a| a.unknown_pricing).sum();
    let mut model_list:Vec<Value>=by_model.into_iter().map(|((provider,model),a)|{
        let known = a.unknown_pricing == 0;
        json!({"provider":provider,"model":model,
        "requests":a.requests,"tokens_in":a.tin,"tokens_out":a.tout,"errors":a.errors,"cost_usd":a.cost,
        "pricing_known":known,"pricing_status":if known { "diketahui" } else { "tanpa_harga" },
        "cost_estimated":!known})}).collect();
    model_list.sort_by(|a,b|b["requests"].as_i64().cmp(&a["requests"].as_i64()));
    (StatusCode::OK,Json(json!({"total_requests":total_req,"total_tokens_in":total_in,"total_tokens_out":total_out,
        "total_cost_usd":total_cost,"total_cost_idr":total_cost*rate,"idr_rate":rate,
        "unknown_pricing_requests":unknown_pricing_requests,
        "cost_estimated":unknown_pricing_requests > 0,
        "by_day":by_day.into_iter().map(|(day,a)|json!({"day":day,"requests":a.requests,"tokens_in":a.tin,
            "tokens_out":a.tout,"errors":a.errors,"cost_usd":a.cost})).collect::<Vec<_>>(),
        "by_provider":prov_list,"by_model":model_list,
        "by_gateway_key":by_gw.into_iter().map(|(name,a)|json!({"name":name,"requests":a.requests,
            "tokens":a.tin+a.tout,"cost_usd":a.cost})).collect::<Vec<_>>(),
        "pricing":pricing}))).into_response()
}
#[derive(Deserialize)]
struct PricingBody{ #[serde(default)] idr_rate:Option<f64>, #[serde(default)] items:Vec<PricingItem>,
    #[serde(default)] delete_items:Vec<PricingDelete> }
#[derive(Deserialize)]
struct PricingItem{ provider:String, model:String, input_usd_per_1m:f64, output_usd_per_1m:f64 }
#[derive(Deserialize)]
struct PricingDelete{ provider:String, model:String }
async fn api_put_pricing(State(st):State<Shared>,headers:HeaderMap,Json(b):Json<PricingBody>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    // Batas wajar: jumlah entri, panjang nama, harga, kurs.
    if b.items.len() > 500 || b.delete_items.len() > 500 {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":"Pricing maksimal 500 entri per simpan/hapus"}))).into_response();
    }
    if let Some(rate)=b.idr_rate { if rate<=0.0 || rate>10_000_000.0 || !rate.is_finite() {
        return (StatusCode::BAD_REQUEST,Json(json!({"error":"Kurs IDR harus positif dan wajar (maks 10000000)"}))).into_response(); } }
    for it in &b.items {
        if it.provider.trim().is_empty() || it.provider.trim().chars().count()>120
            || it.model.trim().is_empty() || it.model.trim().chars().count()>200
            || it.input_usd_per_1m<0.0 || it.output_usd_per_1m<0.0
            || it.input_usd_per_1m>1_000_000.0 || it.output_usd_per_1m>1_000_000.0
            || !it.input_usd_per_1m.is_finite() || !it.output_usd_per_1m.is_finite() {
            return (StatusCode::BAD_REQUEST,Json(json!({"error":"Harga pricing tidak boleh negatif, kosong, atau di luar batas wajar"}))).into_response();
        }
    }
    for it in &b.delete_items {
        if it.provider.trim().is_empty() || it.provider.trim().chars().count()>120
            || it.model.trim().is_empty() || it.model.trim().chars().count()>200 {
            return (StatusCode::BAD_REQUEST,Json(json!({"error":"Entri hapus pricing tidak valid"}))).into_response();
        }
    }
    let db=lock_db(&st);
    if let Err(e)=db.execute_batch("BEGIN IMMEDIATE") {
        return (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response();
    }
    let fail=|db:&Connection,e:String|->Response{
        let _ = db.execute_batch("ROLLBACK");
        (StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e}))).into_response()
    };
    if let Some(rate)=b.idr_rate{ kv_set(&db,"idr_rate",&rate.to_string()); }
    let mut saved=0usize;
    let mut saved_keys: Vec<(String, String)> = Vec::new();
    for it in &b.items {
        // Simpan kanonis: prefix custom -> custom:id, prefix
        // bawaan -> provider_id, sama seperti lookup usage.
        let provider=normalize_pricing_provider_db(&db,&it.provider);
        let model=normalize_pricing_model(&it.model);
        match db.execute("INSERT INTO pricing(provider,model,input_usd_per_1m,output_usd_per_1m) VALUES(?1,?2,?3,?4)
            ON CONFLICT(provider,model) DO UPDATE SET input_usd_per_1m=?3,output_usd_per_1m=?4",
            params![provider,model,it.input_usd_per_1m,it.output_usd_per_1m]){
            Ok(_)=>{
                // Entri duplikat (termasuk varian case) dalam satu
                // simpan dihitung satu baris, bukan dua.
                let key=(provider.clone(),model.clone());
                if !saved_keys.contains(&key) {
                    saved_keys.push(key);
                    saved+=1;
                }
                // Bersihkan semua sisa alias (case, custom:01,
                // prefix lama) + tombstone semua bentuk.
                delete_pricing_alias_rows(&db,"pricing",&provider,
                    &model,true);
                delete_pricing_alias_rows(&db,"pricing_tombstones",
                    &provider,&model,false);
            }
            Err(e)=>return fail(&db,e.to_string()),
        }
    }
    let mut deleted=0usize;
    for it in &b.delete_items {
        let provider=normalize_pricing_provider_db(&db,&it.provider);
        let model=normalize_pricing_model(&it.model);
        // Hapus semua bentuk alias/case supaya baris lama tidak
        // tertinggal; deleted hanya baris yang benar-benar terhapus.
        deleted+=delete_pricing_alias_rows(&db,"pricing",&provider,
            &model,false);
        // Tombstone kanonis: harga default terhapus tidak bangkit
        // lagi saat restart/seed berikutnya. Alias tombstone lama
        // dibersihkan supaya hanya bentuk kanonis yang tersisa.
        delete_pricing_alias_rows(&db,"pricing_tombstones",&provider,
            &model,true);
        if let Err(e)=db.execute("INSERT OR IGNORE INTO pricing_tombstones(provider,model,deleted_at) VALUES(?1,?2,?3)",
            params![provider,model,now_secs()]) {
            return fail(&db,e.to_string());
        }
    }
    if let Err(e)=db.execute_batch("COMMIT") {
        return fail(&db,e.to_string());
    }
    (StatusCode::OK,Json(json!({"ok":true,"saved":saved,"deleted":deleted}))).into_response()
}

// ---------- Health check dan console log ----------
fn health_items(st:&Shared)->Vec<Value>{
    let mut items=Vec::new();
    { let db=lock_db(&st);
    // Label/enabled/cooldown dari key saat ini, bukan salinan lama di
    // health_results; key terhapus tidak tampil. health_status jujur:
    // nonaktif/istirahat mengalahkan hasil tes lama yang ok.
    if let Ok(mut stmt)=db.prepare("SELECT h.owner,h.key_id,k.label,h.ok,h.status,h.latency_ms,h.error,h.checked_at,k.enabled,k.cooldown_until FROM health_results h JOIN pool_keys k ON k.id=h.key_id ORDER BY h.owner,k.label"){
        let now=now_secs();
        if let Ok(rows)=stmt.query_map([],|r|{
            let ok=r.get::<_,i64>(3)?!=0;
            let enabled=r.get::<_,i64>(8)?!=0;
            let cooldown_until:i64=r.get(9)?;
            let health_status=if !enabled { "nonaktif" }
                else if cooldown_until>now { "istirahat" }
                else if ok { "sehat" } else { "gagal" };
            Ok(json!({"owner":r.get::<_,String>(0)?,"key_id":r.get::<_,i64>(1)?,
            "label":r.get::<_,String>(2)?,"name":r.get::<_,String>(0)?,"ok":ok && enabled && cooldown_until<=now,
            "status":r.get::<_,i64>(4)?,"latency_ms":r.get::<_,i64>(5)?,"error":r.get::<_,String>(6)?,
            "checked_at":r.get::<_,i64>(7)?,"enabled":enabled,
            "cooldown_until":cooldown_until,"health_status":health_status}))
        }){
            items=rows.filter_map(|r|r.ok()).collect();
        }
    }; }
    for it in items.iter_mut(){
        if let Some(owner)=it.get("owner").and_then(|o|o.as_str()).map(|s|s.to_string()){
            let owner=canonical_pool_owner(&owner);
            it["owner"]=json!(owner);
            it["name"]=json!(owner_display(st,&owner));
        }
    }
    let mut seen=std::collections::HashSet::new();
    items.retain(|it| seen.insert(it["key_id"].as_i64().unwrap_or(0)));
    items
}
async fn api_health(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    let items=health_items(&st);
    let healthy=items.iter().filter(|i|i["health_status"]=="sehat").count();
    (StatusCode::OK,Json(json!({"items":items,"total":items.len(),"healthy":healthy}))).into_response()
}
async fn api_health_check_all(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let keys:Vec<PoolKey>={ let db=lock_db(&st);
        let mut owners=Vec::new();
        if let Ok(mut stmt)=db.prepare("SELECT DISTINCT owner FROM pool_keys WHERE enabled=1"){
            if let Ok(rows)=stmt.query_map([],|r|r.get::<_,String>(0)){
                for o in rows.filter_map(|r|r.ok()) {
                    let o=canonical_pool_owner(&o);
                    if !owners.contains(&o) { owners.push(o); }
                }
            }
        }
        let mut keys=Vec::new();
        for owner in &owners {
            keys.extend(pool_keys_for(&db,owner).into_iter().filter(|k|k.enabled));
        } keys };
    let _ = test_pool_keys_deadline(&st, keys,
        std::time::Duration::from_secs(BULK_TEST_BUDGET_SECS)).await;
    api_health(State(st),headers).await
}
async fn api_logs(State(st):State<Shared>,headers:HeaderMap,
    axum::extract::Query(q):axum::extract::Query<HashMap<String,String>>)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    let limit: i64=q.get("limit").and_then(|v|v.parse().ok()).unwrap_or(100).clamp(1,500);
    let db=lock_db(&st); let mut items=Vec::new();
    if let Ok(mut stmt)=db.prepare("SELECT id,ts,provider,model,status,latency_ms,key_label,message FROM console_logs ORDER BY id DESC LIMIT ?1"){
        if let Ok(rows)=stmt.query_map(params![limit],|r|Ok(json!({"id":r.get::<_,i64>(0)?,"ts":r.get::<_,i64>(1)?,
            "provider":r.get::<_,String>(2)?,"model":r.get::<_,String>(3)?,"status":r.get::<_,i64>(4)?,
            "latency_ms":r.get::<_,i64>(5)?,"key_label":r.get::<_,String>(6)?,"message":r.get::<_,String>(7)?}))){
            items=rows.filter_map(|r|r.ok()).collect();
        }
    }
    (StatusCode::OK,Json(json!({"items":items}))).into_response()
}
async fn api_logs_clear(State(st):State<Shared>,headers:HeaderMap)->Response{
    if let Some(r)=check_auth_response(&st,&headers){return r;}
    if let Some(r)=locked_write_guard(&st){return r;}
    let db=lock_db(&st);
    match db.execute("DELETE FROM console_logs",[]){
        Ok(n)=>(StatusCode::OK,Json(json!({"ok":true,"deleted":n}))).into_response(),
        Err(e)=>(StatusCode::INTERNAL_SERVER_ERROR,Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn dashboard_handler(headers: HeaderMap) -> Response {
    let etag = format!("\"{}\"", &hex_bytes(&sha256(DASHBOARD_GZ))[..32]);
    if headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()) == Some(etag.as_str()) {
        return Response::builder().status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, &etag)
            .header(header::CACHE_CONTROL, "private, no-cache")
            .body(Body::empty()).unwrap();
    }
    let accept_gzip = headers.get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok()).map(|v| v.contains("gzip")).unwrap_or(false);
    let mut builder = Response::builder().status(200)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header(header::VARY, "Accept-Encoding");
    if accept_gzip {
        builder = builder.header(header::CONTENT_ENCODING, "gzip");
        builder.body(Body::from(DASHBOARD_GZ)).unwrap()
    } else {
        builder.body(Body::from(dashboard_html())).unwrap()
    }
}
async fn security_middleware(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    // Tolak Host bukan loopback: anti DNS rebinding.
    if let Some(host) = req.headers().get(header::HOST).and_then(|v| v.to_str().ok()) {
        let h = host.trim().to_ascii_lowercase();
        let name = if h.starts_with('[') {
            h.split(']').next().unwrap_or("").trim_start_matches('[').to_string()
        } else {
            h.rsplit_once(':').map(|(a, _)| a.to_string()).unwrap_or(h.clone())
        };
        if !matches!(name.as_str(), "127.0.0.1" | "localhost" | "::1") {
            return (StatusCode::FORBIDDEN, Json(json!({"error":{"message":"Host ditolak: gateway hanya untuk loopback","type":"auth_error","code":"host_not_allowed"}}))).into_response();
        }
    }
    let path = req.uri().path().to_string();
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert("content-security-policy",
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'".parse().unwrap());
    headers.insert("x-frame-options", "DENY".parse().unwrap());
    headers.insert("x-content-type-options", "nosniff".parse().unwrap());
    headers.insert("referrer-policy", "no-referrer".parse().unwrap());
    if path.starts_with("/api/") && !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    }
    resp
}

// ---------- Notifikasi bisa ditutup ----------
#[derive(Deserialize)]
struct DismissBody { id: String, #[serde(default)] fingerprint: String, #[serde(default)] level: String }
async fn api_alert_dismiss(State(st): State<Shared>, headers: HeaderMap, Json(b): Json<DismissBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    if b.id.trim().is_empty() || b.id.len() > 200 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"id notifikasi tidak valid"}))).into_response();
    }
    let db = lock_db(&st);
    if b.id.len() > 200 || b.fingerprint.len() > 200 || b.level.len() > 32 {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"notifikasi tidak valid"}))).into_response();
    }
    match db.execute("INSERT INTO dismissed_alerts(id,fingerprint,level,dismissed_at) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET fingerprint=?2,level=?3,dismissed_at=?4",
        params![b.id.trim(), b.fingerprint, b.level, now_secs()]) {
        Ok(_) => (StatusCode::OK, Json(json!({"ok":true}))).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":e.to_string()}))).into_response(),
    }
}
async fn api_alert_reset(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if let Some(r) = locked_write_guard(&st) { return r; }
    let db = lock_db(&st);
    let n = db.execute("DELETE FROM dismissed_alerts", []).unwrap_or(0);
    (StatusCode::OK, Json(json!({"ok":true,"reset":n}))).into_response()
}

// ---------- Dekripsi permanen sekali database lama ----------
// Password master/enkripsi sudah dihapus: tidak ada enable/unlock/lock/
// rotate/disable. Satu-satunya jalur tersisa membuka database lama yang
// terenkripsi menjadi plaintext permanen, sesudah itu kv enkripsi dibuang
// dan endpoint ini tidak aktif lagi (409).
#[derive(Deserialize)]
struct MasterBody { #[serde(default)] password: String }
static ENCRYPTION_OP: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
fn encryption_op_lock() -> std::sync::MutexGuard<'static, ()> {
    lock(ENCRYPTION_OP.get_or_init(|| Mutex::new(())))
}
/// Verifikasi password lama. Password salah = 403, BUKAN 401: 401 di
/// dashboard berarti sesi/API key lokal ditolak, UI menghapus key
/// tersimpan dan memaksa login ulang, jadi satu typo password migrasi
/// mengunci user keluar dari panel migrasi itu sendiri. Salt/verifier
/// hilang atau rusak = 409 (bukan kesalahan password, tidak dihitung
/// rate limit, pesannya tidak menyalahkan password user).
fn master_verify(db: &Connection, password: &str)
    -> Result<[u8; 32], (StatusCode, String)> {
    let corrupt = |what: &str| (StatusCode::CONFLICT, format!(
        "{} enkripsi lama hilang/rusak, password tidak bisa diverifikasi. \
         Restore backup database lama yang utuh, lalu coba lagi", what));
    let salt_b64 = kv_get(db, "encryption_salt").ok_or_else(|| corrupt("salt"))?;
    let verifier = kv_get(db, "encryption_verifier").ok_or_else(|| corrupt("verifier"))?;
    let salt = b64_decode_std(&salt_b64).ok_or_else(|| corrupt("salt"))?;
    let key = derive_master(password, &salt).map_err(|_| corrupt("salt"))?;
    match decrypt_with(&key, &verifier) {
        Some(v) if v == "neko-verify-v1" => Ok(key),
        _ => Err((StatusCode::FORBIDDEN, "password lama salah".into())),
    }
}
/// Single-flight migrasi lewat HTTP: hanya satu percobaan Argon2id
/// (19 MiB) + backup/VACUUM berjalan sekaligus. Percobaan bersamaan
/// ditolak 409 langsung, bukan antre memblokir worker async dan
/// menumpuk memori Argon2 di Termux sampai server tidak responsif.
static MIGRATE_INFLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
struct FlagGuard<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for FlagGuard<'_> {
    fn drop(&mut self) { self.0.store(false, std::sync::atomic::Ordering::SeqCst); }
}
fn try_acquire_flag(flag: &std::sync::atomic::AtomicBool) -> Option<FlagGuard<'_>> {
    flag.compare_exchange(false, true,
        std::sync::atomic::Ordering::SeqCst,
        std::sync::atomic::Ordering::SeqCst).ok().map(|_| FlagGuard(flag))
}
/// Dekripsi permanen: verifikasi password, backup dulu, dekripsi semua
/// nilai "enc:v1:..." ke plaintext dalam satu transaksi, hapus kv
/// enkripsi. Password salah / nilai rusak / backup gagal = tidak ada
/// perubahan sama sekali.
fn migrate_decrypt(st: &Shared, password: &str) -> Result<Value, (StatusCode, String)> {
    if password.len() > 1024 {
        return Err((StatusCode::BAD_REQUEST, "password lama terlalu panjang".into()));
    }
    let _op = encryption_op_lock();
    // Jalur pemulihan parsial tanpa restart: marker mode saja dan
    // semua nilai sudah plaintext berarti tidak ada yang perlu
    // didekripsi; bersihkan marker, jangan minta password yang tidak
    // akan pernah bisa diverifikasi.
    {
        let db = lock_db(st);
        if migration_needed_db(&db) && recover_partial_encryption_marker(&db) {
            drop(db);
            invalidate_caches(st);
            return Ok(json!({"ok":true,"decrypted":0,"migrated":0,
                "recovered_partial_marker":true,
                "encryption_locked":false,"migration_needed":false}));
        }
    }
    let key = {
        let db = lock_db(st);
        if !migration_needed_db(&db) {
            return Err((StatusCode::CONFLICT,
                "Database tidak terenkripsi, migrasi dekripsi tidak diperlukan".into()));
        }
        master_verify(&db, password)?
    };
    {
        let db = lock_db(st);
        let bad = count_undecryptable(&db, &key);
        if bad > 0 {
            return Err((StatusCode::CONFLICT, format!(
                "{} nilai terenkripsi tidak bisa dibuka password ini, migrasi dibatalkan supaya tidak hilang permanen", bad)));
        }
    }
    let backup = create_backup(st, "pre-migrate-decrypt", false)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR,
            format!("Backup sebelum migrasi gagal, dekripsi dibatalkan: {}", e)))?;
    let backup_name = backup["name"].as_str().unwrap_or("").to_string();
    let result = {
        let db = lock_db(st);
        // Cek ulang di bawah lock: keadaan bisa berubah sejak verifikasi.
        if !migration_needed_db(&db) {
            return Err((StatusCode::CONFLICT,
                "Database tidak terenkripsi, migrasi dekripsi tidak diperlukan".into()));
        }
        if db.execute_batch("BEGIN IMMEDIATE").is_err() {
            return Err((StatusCode::INTERNAL_SERVER_ERROR,
                "transaksi migrasi dekripsi gagal dimulai".into()));
        }
        // Cek ulang di dalam transaksi: nilai enc: yang tidak bisa
        // dibuka tidak boleh tertinggal diam-diam sesudah kv enkripsi
        // dibuang (salt hilang = ciphertext itu hilang permanen).
        let bad = count_undecryptable(&db, &key);
        // Duplikat UNIQUE sesudah dekripsi digabungkan dulu di transaksi
        // yang sama, bukan gagal berulang dengan error SQLite mentah.
        let mut merged = 0usize;
        let r = if bad > 0 {
            Err(format!("{} nilai terenkripsi tidak bisa dibuka password ini, \
                migrasi dibatalkan supaya tidak hilang permanen", bad))
        } else {
            match dedupe_decrypted_credentials(&db, &key) {
                Ok(m) => { merged = m; transform_credentials(&db, &|v| {
                if v.starts_with("enc:v1:") {
                    decrypt_with(&key, v).unwrap_or_else(|| v.to_string())
                } else { v.to_string() }
            }) }
                Err(e) => Err(e),
            }
        };
        let mut commit_err: Option<String> = None;
        if r.is_ok() {
            // Hapus kv enkripsi wajib berhasil dalam transaksi yang
            // sama; gagal = rollback, bukan plaintext tapi tetap 423.
            if let Err(e) = db.execute(
                "DELETE FROM kv WHERE k IN ('encryption_salt','encryption_verifier','encryption_mode')",
                []) {
                commit_err = Some(e.to_string());
            }
            if commit_err.is_none() {
                if let Err(e) = db.execute_batch("COMMIT") {
                    commit_err = Some(e.to_string());
                }
            }
            if commit_err.is_some() { let _ = db.execute_batch("ROLLBACK"); }
        } else { let _ = db.execute_batch("ROLLBACK"); }
        match commit_err { Some(e) => Err(e), None => r.map(|n| (n, merged)) }
    };
    match result {
        Ok((n, merged)) => {
            // Bersihkan sisa halaman ciphertext dari file database.
            { let db = lock_db(st);
              let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;"); }
            invalidate_caches(st);
            Ok(json!({"ok":true,"decrypted":n,"migrated":n,
                "duplicates_merged":merged,
                "encryption_locked":false,"migration_needed":false,
                "backup":backup_name}))
        }
        Err(e) => {
            // Sisa tabrakan UNIQUE yang tidak tertangkap penggabungan
            // di atas: pesan jelas + jalur pemulihan, bukan error
            // SQLite mentah yang berulang tiap percobaan.
            let msg = if e.contains("UNIQUE constraint") {
                format!("Migrasi dibatalkan: ada kredensial duplikat yang \
                    bertabrakan sesudah dekripsi. Tidak ada perubahan; \
                    keadaan sebelum migrasi tersimpan di backup {}. \
                    Hapus duplikatnya dari backup/database lama yang utuh, \
                    lalu coba lagi. Detail: {}", backup_name, e)
            } else { e };
            Err((StatusCode::CONFLICT, msg))
        }
    }
}
async fn api_migrate_decrypt(State(st): State<Shared>, headers: HeaderMap,
                             Json(b): Json<MasterBody>) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    if b.password.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"password lama wajib diisi"}))).into_response();
    }
    if b.password.len() > 1024 {
        return (StatusCode::BAD_REQUEST, Json(json!({"ok":false,
            "error":"password lama terlalu panjang"}))).into_response();
    }
    if !auth_rate_ok(&st, "migrate-decrypt") {
        let retry = auth_retry_after(&st, "migrate-decrypt").max(1);
        let mut resp = no_store_json(StatusCode::TOO_MANY_REQUESTS, json!({"ok":false,
            "error":format!("Terlalu banyak percobaan password, coba lagi dalam {} detik", retry),
            "retry_after_secs":retry,
            "encryption_locked":encryption_locked(&st),
            "migration_needed":encryption_locked(&st)}));
        resp.headers_mut().insert(header::RETRY_AFTER,
            retry.to_string().parse().unwrap());
        return resp;
    }
    // Satu percobaan sekaligus; yang bersamaan 409 langsung dan tidak
    // dihitung rate limit (bukan kegagalan password).
    let Some(guard) = try_acquire_flag(&MIGRATE_INFLIGHT) else {
        return no_store_json(StatusCode::CONFLICT, json!({"ok":false,
            "error":"Migrasi dekripsi sedang berjalan, tunggu sampai selesai lalu coba lagi",
            "encryption_locked":encryption_locked(&st),
            "migration_needed":encryption_locked(&st)}));
    };
    // Argon2id + backup VACUUM + VACUUM itu CPU/IO blocking: jalankan
    // di blocking pool, jangan memblokir worker async (healthz/chat
    // lain harus tetap dijawab selama migrasi).
    let st2 = st.clone();
    let password = b.password.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        migrate_decrypt(&st2, &password)
    }).await;
    let result = match joined {
        Ok(r) => r,
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR,
            format!("migrasi dekripsi gagal dijalankan: {}", e))),
    };
    match result {
        Ok(v) => { auth_record(&st, "migrate-decrypt", true);
            no_store_json(StatusCode::OK, v) }
        Err((status, e)) => {
            // Hanya password salah (403) yang dihitung rate limit;
            // salt rusak/backup gagal/409 tidak mengunci user.
            if status == StatusCode::FORBIDDEN {
                auth_record(&st, "migrate-decrypt", false);
            }
            let code = if status == StatusCode::FORBIDDEN {
                "migration_password_wrong"
            } else { "migration_failed" };
            no_store_json(status, json!({"ok":false,"error":e,"code":code,
                "encryption_locked":encryption_locked(&st),
                "migration_needed":encryption_locked(&st)}))
        }
    }
}

// ---------- Endpoint sisa ----------
async fn count_tokens(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    // Teruskan respons auth apa adanya (401/423/429), jangan samarkan
    // database terkunci menjadi 401.
    if let Err(r) = gateway_auth(&st, &headers, Some(&model)) {
        return r;
    }
    let n = (body.to_string().len() as i64 / 4).clamp(1, 65536);
    (StatusCode::OK, Json(json!({"input_tokens":n,"tokens":n,"model":model,
        "note":"estimasi lokal gateway, bukan hitungan tokenizer upstream"}))).into_response()
}
/// IP tidak publik untuk SSRF guard: privat/loopback/link-local/
/// unspecified/CGNAT/benchmark/documentation/multicast/reserved,
/// termasuk IPv4-mapped IPv6 yang menunjuk IPv4 tidak publik.
fn ip_is_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v) => v.is_private() || v.is_loopback()
            || v.is_link_local() || v.is_unspecified() || v.is_multicast()
            || v.octets()[0] == 0
            || (v.octets()[0] == 100 && (64..128).contains(&v.octets()[1]))
            || (v.octets()[0] == 198 && (18..20).contains(&v.octets()[1]))
            || (v.octets()[0] == 192 && v.octets()[1] == 0 && v.octets()[2] == 0)
            || v.octets()[0] >= 240 || v.is_broadcast() || v.is_documentation(),
        std::net::IpAddr::V6(v) => v.is_loopback() || v.is_unspecified()
            || v.is_multicast()
            || (v.segments()[0] & 0xfe00) == 0xfc00
            || (v.segments()[0] & 0xffc0) == 0xfe80
            || (v.segments()[0] == 0x2001 && v.segments()[1] == 0x0db8)
            || v.to_ipv4_mapped()
                .map(|m| ip_is_private(std::net::IpAddr::V4(m)))
                .unwrap_or(false),
    }
}
fn url_is_private(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let h = h.strip_suffix('.').unwrap_or(&h);
    if h == "localhost" || h.ends_with(".local") || h.ends_with(".internal") {
        return true;
    }
    // host_str IPv6 tanpa kurung dari reqwest::Url; parse langsung.
    h.parse::<std::net::IpAddr>().map(ip_is_private).unwrap_or(false)
}
/// Pilih satu alamat pin dari hasil lookup yang SEMUA-nya sudah
/// divalidasi publik: utamakan IPv4 (jaringan Termux sering tanpa
/// rute IPv6), selain itu alamat pertama. None = tidak ada alamat.
fn choose_pinned_addr(addrs: &[std::net::SocketAddr])
    -> Option<std::net::SocketAddr> {
    addrs.iter().find(|a| a.is_ipv4()).or_else(|| addrs.first()).copied()
}
#[derive(Deserialize)]
struct FetchBody { url: String, #[serde(default)] max_chars: usize }
async fn web_fetch(State(st): State<Shared>, headers: HeaderMap, Json(b): Json<FetchBody>) -> Response {
    // Restriksi + limit gateway berlaku juga di web fetch: key
    // dengan allowed_models/allowed_providers tidak boleh fetch
    // (fetch bukan model/provider yang diizinkan), dan key berlimit
    // mereservasi estimasi max_chars/4 token lalu usage aktual
    // dicatat, sama seperti media.
    let gw = match gateway_auth(&st, &headers, None) {
        Ok(g) => g, Err(r) => return r };
    if gw > 0 {
        if let Some((am, ap)) = gateway_restrictions(&st, gw) {
            if !am.is_empty() || !ap.is_empty() {
                return (StatusCode::FORBIDDEN, Json(json!({"error":{
                    "message":"Web fetch tidak diizinkan untuk key gateway dengan restriksi model/provider",
                    "type":"gateway_key_error","code":"model_not_allowed"}}))).into_response();
            }
        }
    }
    let max_chars = if b.max_chars == 0 { 20000 } else { b.max_chars.min(100000) };
    let est = ((max_chars as i64) / 4).max(1);
    let (_, reservation) = match gateway_auth_reserve(&st, &headers, None, est) {
        Ok(v) => v, Err(r) => return r };
    let resp = web_fetch_inner(&st, &b, gw).await;
    release_gateway_reservation(&st, gw, reservation);
    resp
}
async fn web_fetch_inner(st: &Shared, b: &FetchBody, gw: i64) -> Response {
    let parsed = match reqwest::Url::parse(&b.url) { Ok(u) => u, Err(_) =>
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"URL tidak valid"}}))).into_response() };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().map(url_is_private).unwrap_or(true) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"URL ditolak: hanya http/https publik, alamat privat/loopback dilarang (SSRF guard)"}}))).into_response();
    }
    // SSRF + DNS rebinding guard: hostname di-lookup SEKALI di sini,
    // SEMUA IP hasil wajib publik, lalu IP terpilih di-pin ke client
    // khusus lewat resolve(host, addr) supaya reqwest tidak resolve
    // ulang (jawaban DNS kedua yang privat tidak pernah dipakai).
    // Lookup gagal/kosong = fail-closed 502, bukan lanjut tanpa pin.
    // IP literal sudah divalidasi url_is_private di atas dan tidak
    // butuh pin. Redirect tetap none di client khusus ini.
    let host = parsed.host_str().unwrap_or_default().to_string();
    let mut builder = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none());
    if host.parse::<std::net::IpAddr>().is_err() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addrs: Vec<std::net::SocketAddr> =
            match tokio::net::lookup_host((host.as_str(), port)).await {
                Ok(iter) => iter.collect(),
                Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"error":
                    {"message":format!("lookup hostname gagal, fetch dibatalkan (SSRF guard): {}",
                        redact_secrets(&e.to_string()))}}))).into_response(),
            };
        if addrs.is_empty() {
            return (StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":
                "lookup hostname kosong, fetch dibatalkan (SSRF guard)"}}))).into_response();
        }
        if addrs.iter().any(|a| ip_is_private(a.ip())) {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":
                "URL ditolak: hostname resolve ke alamat privat (SSRF guard)"}}))).into_response();
        }
        let pinned = choose_pinned_addr(&addrs).unwrap();
        builder = builder.resolve(&host, pinned);
    }
    let client = match builder.build() {
        Ok(c) => c,
        Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({"error":
            {"message":redact_secrets(&e.to_string())}}))).into_response(),
    };
    match client.get(parsed.clone()).timeout(std::time::Duration::from_secs(20))
        .header(header::USER_AGENT, "NekoRouter/0.8 web-fetch").send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let bytes = read_body_limited(resp, 2 * 1024 * 1024).await.unwrap_or_default();
            let raw = String::from_utf8_lossy(&bytes).into_owned();
            // Strip tag sederhana untuk teks terbaca.
            let mut text = String::new(); let mut in_tag = false;
            for ch in raw.chars() {
                match ch { '<' => in_tag = true, '>' => { in_tag = false; text.push(' '); }
                    _ if !in_tag => text.push(ch), _ => {} }
            }
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let max = if b.max_chars == 0 { 20000 } else { b.max_chars.min(100000) };
            let truncated: String = text.chars().take(max).collect();
            let chars = truncated.chars().count();
            if gw > 0 {
                // Usage aktual fetch masuk hitungan limit gateway.
                let db = lock_db(st);
                let _ = db.execute(
                    "INSERT INTO usage(ts,provider,model,status,latency_ms,tokens_in,tokens_out,gateway_key_id,key_label) VALUES(?1,'web-fetch',?2,?3,0,?4,0,?5,'')",
                    params![now_secs(), host, status as i64,
                            ((chars as i64) / 4).max(1), gw]);
                let _ = db.execute(
                    "UPDATE gateway_keys SET last_used_at=?2 WHERE id=?1",
                    params![gw, now_secs()]);
            }
            (StatusCode::OK, Json(json!({"url":b.url,"status":status,"text":truncated,
                "chars":chars}))).into_response()
        }
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({"error":{"message":redact_secrets(&e.to_string())}}))).into_response(),
    }
}
async fn compact_context(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    if let Err(r) = validate_generation_params(&body) { return r; }
    let model = body.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();
    if model.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"model wajib untuk compact"}}))).into_response();
    }
    let (gw, reservation) = match gateway_auth_reserve(&st, &headers, Some(&model), estimate_tokens(&body)) {
        Ok(v) => v, Err(r) => return r };
    let input = body.get("input").or_else(|| body.get("messages")).cloned().unwrap_or(json!([]));
    let mut summary_req = json!({"model":model,"stream":false,"messages":[
        {"role":"system","content":"Ringkas konteks percakapan berikut menjadi konteks padat yang mempertahankan fakta, keputusan, kode, dan tugas terbuka. Jawab hanya ringkasannya."},
        {"role":"user","content":input.to_string()}]});
    // Batas output klien compact diteruskan ke request ringkasan.
    if let Some(n) = translate::client_output_limit(&body) {
        summary_req["max_tokens"] = json!(n);
    }
    let resp = GATEWAY_RESERVATION.scope(reservation,
        GATEWAY_KEY_ID.scope(gw, run_chat(&st, summary_req))).await;
    release_gateway_reservation(&st, gw, reservation);
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap_or_default();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    if !status.is_success() {
        return (status, Json(v)).into_response();
    }
    let summary = v["choices"][0]["message"]["content"].as_str().unwrap_or("").to_string();
    (StatusCode::OK, Json(json!({"object":"response.compaction","model":model,
        "output":[{"type":"compaction","summary":summary}],
        "compacted_input":[{"role":"system","content":summary}]}))).into_response()
}
async fn mcp_handler(State(st): State<Shared>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let gw = match gateway_auth(&st, &headers, None) { Ok(g) => g, Err(r) => return r };
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    if method.starts_with("notifications/") {
        return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
    }
    let result = match method {
        "initialize" => json!({"protocolVersion":"2024-11-05",
            "capabilities":{"tools":{}},"serverInfo":{"name":"nekorouter","version":VERSION}}),
        "tools/list" => json!({"tools":[
            {"name":"list_models","description":"Daftar model aktif gateway","inputSchema":{"type":"object","properties":{}}},
            {"name":"chat","description":"Chat completion lewat gateway","inputSchema":{"type":"object",
                "properties":{"model":{"type":"string"},"prompt":{"type":"string"}},"required":["model","prompt"]}}]}),
        "tools/call" => {
            let name = body["params"]["name"].as_str().unwrap_or("");
            match name {
                "list_models" => {
                    let models: Vec<String> = filter_models_for_gateway(&st, gw, active_models(&st)).iter()
                        .filter_map(|m| m["id"].as_str().map(|s| s.to_string())).collect();
                    json!({"content":[{"type":"text","text":models.join("\n")}]})
                }
                "chat" => {
                    let model = body["params"]["arguments"]["model"].as_str().unwrap_or("").to_string();
                    let prompt = body["params"]["arguments"]["prompt"].as_str().unwrap_or("").to_string();
                    let est = estimate_tokens(&json!({"model":model,
                        "messages":[{"role":"user","content":prompt}]}));
                    let reserve = gateway_auth_reserve(&st, &headers, Some(&model), est);
                    if reserve.is_err() {
                        return (StatusCode::OK, Json(json!({"jsonrpc":"2.0","id":id,
                            "error":{"code":-32001,"message":"model tidak diizinkan untuk key gateway ini"}}))).into_response();
                    }
                    let (_, reservation) = reserve.unwrap();
                    let resp = GATEWAY_RESERVATION.scope(reservation,
                        GATEWAY_KEY_ID.scope(gw, run_chat(&st, json!({"model":model,"stream":false,
                        "messages":[{"role":"user","content":prompt}]})))).await;
                    release_gateway_reservation(&st, gw, reservation);
                    let bytes = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap_or_default();
                    let v: Value = serde_json::from_slice(&bytes).unwrap_or(json!({}));
                    let text = v["choices"][0]["message"]["content"].as_str()
                        .unwrap_or("").to_string();
                    json!({"content":[{"type":"text","text":if text.is_empty() { v.to_string() } else { text }}]})
                }
                _ => return (StatusCode::OK, Json(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32602,"message":"tool tidak dikenal"}}))).into_response(),
            }
        }
        "ping" => json!({}),
        _ => return (StatusCode::OK, Json(json!({"jsonrpc":"2.0","id":id,
            "error":{"code":-32601,"message":"method tidak dikenal"}}))).into_response(),
    };
    (StatusCode::OK, Json(json!({"jsonrpc":"2.0","id":id,"result":result}))).into_response()
}

// ---------- Health identitas (challenge-proof) ----------
// GET /healthz tanpa challenge tetap {ok,version} untuk kompatibilitas.
// Dengan ?challenge=<64hex> server membuktikan identitas instance ini:
// proof = hex HMAC-SHA256(local_key,
//   "nekorouter-health-v1\n{challenge}\n{pid}\n{version}\n{port}\n{data_dir}\n{start_time}")
// local_key tidak pernah dikirim; cli yang tahu key bisa memverifikasi
// bahwa pendengar di port itu gateway miliknya, bukan aplikasi asing.
fn valid_challenge(challenge: &str) -> bool {
    challenge.len() == 64 && challenge.bytes().all(|b| b.is_ascii_hexdigit())
}
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
/// Ok(None) = tanpa challenge. Err = challenge ganda (ambigu, tolak).
fn extract_challenge(query: Option<&str>) -> Result<Option<String>, ()> {
    let mut found: Option<String> = None;
    for pair in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key) == "challenge" {
            if found.is_some() { return Err(()); }
            found = Some(percent_decode(value));
        }
    }
    Ok(found)
}
fn health_proof(local_key: &str, challenge: &str, pid: u32, version: &str,
                port: u16, data_dir: &str, start_time: u64) -> String {
    let msg = format!("nekorouter-health-v1\n{}\n{}\n{}\n{}\n{}\n{}",
        challenge, pid, version, port, data_dir, start_time);
    hex_bytes(&hmac_sha256(local_key.as_bytes(), msg.as_bytes()))
}
/// Token bucket challenge healthz: burst 120, isi ulang 5/detik per IP
/// peer. CLI verifikasi start/supervisor men-challenge berkali-kali
/// (tiap 200ms selama 3 detik, beberapa operasi berurutan) jadi burst
/// lama 30/1-per-detik gampang habis dan menggagalkan verifikasi sah;
/// 120+5/detik tetap membatasi panen oracle HMAC/data_dir, dan brute
/// force key tidak terbantu: key lokal min 16 byte acak, proof HMAC
/// tidak bisa dibalik dari pasangan challenge-proof yang dipanen.
/// Server hanya bind loopback, jadi bucket per IP praktis bucket
/// loopback; tanpa ConnectInfo (test) satu bucket.
fn health_challenge_allow(map: &mut HashMap<String, (f64, i64)>,
                          peer: &str, now: i64) -> bool {
    const CAPACITY: f64 = 120.0;
    if map.len() > 512 {
        map.retain(|_, (_, at)| now - *at < 120);
    }
    let entry = map.entry(peer.to_string()).or_insert((CAPACITY, now));
    let refill = (now - entry.1).max(0) as f64 * 5.0; // 5 token/detik
    entry.0 = (entry.0 + refill).min(CAPACITY);
    entry.1 = now;
    if entry.0 >= 1.0 { entry.0 -= 1.0; true } else { false }
}
async fn healthz(State(st): State<Shared>,
                 peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
                 uri: axum::http::Uri) -> Response {
    match extract_challenge(uri.query()) {
        Err(()) => (StatusCode::BAD_REQUEST,
            Json(json!({"ok":false,"error":"challenge ganda tidak valid"}))).into_response(),
        Ok(None) => Json(json!({"ok":true,"version":VERSION})).into_response(),
        Ok(Some(challenge)) if !valid_challenge(&challenge) => (StatusCode::BAD_REQUEST,
            Json(json!({"ok":false,"error":"challenge harus 64 karakter hex"}))).into_response(),
        Ok(Some(challenge)) => {
            let peer_key = peer.map(|c| c.0.ip().to_string())
                .unwrap_or_else(|| "loopback".to_string());
            let allowed = {
                let mut map = lock(&st.health_challenge_rate);
                health_challenge_allow(&mut map, &peer_key, now_secs())
            };
            if !allowed {
                let mut resp = (StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"ok":false,"error":"challenge healthz terlalu sering, coba lagi sebentar"})))
                    .into_response();
                resp.headers_mut().insert(header::RETRY_AFTER,
                    "1".parse().unwrap());
                return resp;
            }
            let pid = std::process::id();
            Json(json!({
                "ok": true,
                "version": VERSION,
                "pid": pid,
                "port": st.port,
                "data_dir": st.data_dir,
                "start_time": st.start_time.to_string(),
                "proof": health_proof(&st.local_key, &challenge, pid, VERSION,
                    st.port, &st.data_dir, st.start_time),
            })).into_response()
        }
    }
}

// ---------- Auto-update manual dari dashboard ----------
const UPDATE_REPO: &str = "daoischain-bot/nekorouter";

fn err_resp(status: StatusCode, message: String) -> Response {
    (status, Json(json!({"ok":false,"error":message}))).into_response()
}
/// Versi semver longgar: "v1.2.3" / "1.2" / "1.2.3-beta" -> (1,2,3).
fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let v = v.trim().strip_prefix('v').unwrap_or(v.trim());
    let core = v.split('-').next()?;
    let mut it = core.split('.');
    let major: u64 = it.next()?.parse().ok()?;
    let minor: u64 = it.next()?.parse().ok()?;
    let patch: u64 = match it.next() { Some(p) => p.parse().ok()?, None => 0 };
    if it.next().is_some() { return None; }
    Some((major, minor, patch))
}
fn is_exact_semver(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| {
        !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
            && (p.len() == 1 || !p.starts_with('0'))
    })
}
fn normalize_version(v: &str) -> String {
    v.trim().strip_prefix('v').unwrap_or(v.trim()).to_string()
}
/// Target prerelease semver persis ("0.10.0-beta.1")? Core harus semver
/// persis dan label prerelease [0-9A-Za-z.-] tanpa segmen kosong.
fn is_prerelease_semver(v: &str) -> bool {
    let v = normalize_version(v);
    let Some((core, pre)) = v.split_once('-') else { return false };
    is_exact_semver(core) && !pre.is_empty()
        && pre.split('.').all(|seg| !seg.is_empty()
            && seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}
/// Update hanya ditawarkan bila target semver persis (X.Y.Z, awalan v
/// boleh) dan > berjalan. Downgrade, versi sama, dan prerelease bukan
/// update yang ditawarkan. None bila versi tidak persis/tidak valid
/// ("1.2", "01.2.3", "1.2.3+build", teks bebas).
fn update_available_for(current: &str, target: &str) -> Option<bool> {
    if !is_exact_semver(&normalize_version(current)) { return None; }
    if is_prerelease_semver(target) { return Some(false); }
    if !is_exact_semver(&normalize_version(target)) { return None; }
    Some(parse_semver(target)? > parse_semver(current)?)
}
/// Hash untuk nama file persis di SHA256SUMS ("<hash>  <nama>").
/// Fail-closed: baris tidak valid atau duplikat konflik (nama sama,
/// hash beda) untuk file mana pun = Err, bukan hash pertama yang menang.
/// Duplikat identik boleh. Ok(None) = file tidak ada di sums.
fn expected_hash_for(sums: &str, filename: &str) -> Result<Option<String>, String> {
    let mut seen: HashMap<String, String> = HashMap::new();
    for line in sums.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else {
            return Err(format!("baris SHA256SUMS tidak valid: {:?}",
                strip_control(line)));
        };
        if parts.next().is_some() || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("baris SHA256SUMS tidak valid: {:?}",
                strip_control(line)));
        }
        let name = name.strip_prefix('*').unwrap_or(name);
        let base = name.rsplit('/').next().unwrap_or(name).to_string();
        let hash = hash.to_ascii_lowercase();
        match seen.get(&base) {
            Some(prev) if *prev != hash => {
                return Err(format!(
                    "SHA256SUMS duplikat konflik untuk {}", strip_control(&base)));
            }
            Some(_) => {}
            None => { seen.insert(base, hash); }
        }
    }
    Ok(seen.get(filename).cloned())
}

/// Cek update ringan tapi fail-closed: dist/VERSION harus terikat hash di
/// dist/SHA256SUMS.txt. Gagal fetch / hash tidak cocok / versi invalid =
/// error, tidak pernah mengklaim ada/tidak ada update dari data tak utuh.
/// Retry pasangan karena CDN raw bisa menyajikan VERSION dan SHA256SUMS
/// dari commit berbeda sesaat.
async fn api_update_check(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let mut last = String::new();
    for attempt in 0..3 {
        let bust = format!("?v={}-{}", now_secs(), attempt);
        let fetch = |path: &'static str, limit: usize| {
            let client = st.client.clone();
            let url = format!("https://raw.githubusercontent.com/{}/main/dist/{}{}",
                UPDATE_REPO, path, bust);
            async move {
                let resp = client.get(&url)
                    .timeout(std::time::Duration::from_secs(15)).send().await
                    .map_err(|e| redact_secrets(&e.to_string()))?;
                if !resp.status().is_success() {
                    return Err(format!("{} status {}", path, resp.status()));
                }
                read_body_limited(resp, limit).await
            }
        };
        let version_bytes = match fetch("VERSION", 4096).await {
            Ok(b) => b,
            Err(e) => { last = e; tokio::time::sleep(std::time::Duration::from_millis(400)).await; continue; }
        };
        let sums_bytes = match fetch("SHA256SUMS.txt", 64 * 1024).await {
            Ok(b) => b,
            Err(e) => { last = e; tokio::time::sleep(std::time::Duration::from_millis(400)).await; continue; }
        };
        let sums = String::from_utf8_lossy(&sums_bytes);
        let expected = match expected_hash_for(&sums, "VERSION") {
            Ok(Some(h)) => h,
            Ok(None) => {
                last = "SHA256SUMS tidak memuat hash VERSION".into();
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                continue;
            }
            // Duplikat konflik/baris rusak: pasangan tidak utuh, retry
            // (CDN bisa menyajikan sums lama) lalu error fail-closed.
            Err(e) => {
                last = e;
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                continue;
            }
        };
        if hex_bytes(&sha256(&version_bytes)) != expected {
            last = "hash VERSION tidak cocok dengan SHA256SUMS (CDN belum sinkron)".into();
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            continue;
        }
        // Hash cocok: pasangan utuh, versi invalid adalah kegagalan nyata.
        let latest_raw = String::from_utf8_lossy(&version_bytes).trim().to_string();
        let Some(available) = update_available_for(VERSION, &latest_raw) else {
            return err_resp(StatusCode::BAD_GATEWAY,
                format!("versi di dist/VERSION tidak valid: {:?}", strip_control(&latest_raw)));
        };
        let latest = normalize_version(&latest_raw);
        let prerelease = is_prerelease_semver(&latest_raw);
        let downgrade = !prerelease
            && parse_semver(&latest) < parse_semver(VERSION);
        return (StatusCode::OK, Json(json!({"ok":true,"current":VERSION,"latest":latest,
            "update_available": available, "downgrade": downgrade,
            "prerelease": prerelease,
            "changelog_url":format!("https://github.com/{}/blob/main/CHANGELOG.md", UPDATE_REPO)})))
            .into_response();
    }
    err_resp(StatusCode::BAD_GATEWAY, format!("cek update gagal: {}", last))
}

// ---------- Replace file atomik anti-symlink ----------
fn fsync_dir(dir: &std::path::Path) -> Result<(), String> {
    std::fs::File::open(dir).and_then(|f| f.sync_all())
        .map_err(|e| format!("fsync folder {}: {}", dir.display(), e))
}
/// Tulis file atomik: tmp unik O_EXCL (create_new, tidak mengikuti symlink)
/// di folder tujuan, fsync file, chmod, rename atomik, fsync folder.
/// Rename menimpa symlink tujuan itu sendiri, bukan targetnya.
fn write_atomic_unique(path: &std::path::Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let mut last_err = String::new();
    for _ in 0..8 {
        let tmp = parent.join(format!(".{}.tmp-{}-{}", name,
            std::process::id(), hex_bytes(&urandom_bytes(8))));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; opts.mode(0o600); }
        let mut file = match opts.open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = e.to_string();
                continue;
            }
            Err(e) => return Err(format!("buat tmp {}: {}", tmp.display(), e)),
        };
        let result = (|| -> Result<(), String> {
            file.write_all(bytes).map_err(|e| format!("tulis {}: {}", tmp.display(), e))?;
            #[cfg(unix)]
            { use std::os::unix::fs::PermissionsExt;
              file.set_permissions(std::fs::Permissions::from_mode(mode))
                  .map_err(|e| format!("chmod {}: {}", tmp.display(), e))?; }
            #[cfg(not(unix))]
            let _ = mode;
            file.sync_all().map_err(|e| format!("fsync {}: {}", tmp.display(), e))?;
            drop(file);
            std::fs::rename(&tmp, path)
                .map_err(|e| format!("rename ke {}: {}", path.display(), e))?;
            fsync_dir(parent)
        })();
        if result.is_err() { let _ = std::fs::remove_file(&tmp); }
        return result;
    }
    Err(format!("tmp unik untuk {} selalu tabrakan: {}", path.display(), last_err))
}
fn append_suffix(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    std::path::PathBuf::from(s)
}
fn version_file_path(exe: &std::path::Path) -> std::path::PathBuf {
    exe.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new(".")).join("VERSION")
}
fn write_version_file(exe: &std::path::Path, version: &str) -> Result<(), String> {
    write_atomic_unique(&version_file_path(exe), format!("{}\n", version).as_bytes(), 0o644)
}
/// VERSION.bak = versi isi exe.bak, dipakai supervisor saat rollback
/// memulihkan bak ke exe (VERSION harus ikut versi bak).
fn write_version_bak_file(exe: &std::path::Path, version: &str) -> Result<(), String> {
    let path = exe.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new(".")).join("VERSION.bak");
    write_atomic_unique(&path, format!("{}\n", version).as_bytes(), 0o644)
}
fn backup_metadata_path(data_dir: &str) -> std::path::PathBuf {
    std::path::Path::new(data_dir).join("update-backup.json")
}
fn write_backup_metadata(data_dir: &str, version: &str, sha256_hex: &str,
                         exe: &std::path::Path, bak: &std::path::Path) -> Result<(), String> {
    let body = json!({"version": version, "sha256": sha256_hex,
        "exe": exe.to_string_lossy(), "bak": bak.to_string_lossy()}).to_string();
    write_atomic_unique(&backup_metadata_path(data_dir), body.as_bytes(), 0o600)
}
/// Baca file kecil reguler anti-symlink dengan batas ukuran:
/// symlink_metadata harus file reguler (symlink ditolak), ukuran <= max,
/// buka O_NOFOLLOW (unix) dan baca terbatas max+1. Ok(None) = tidak ada.
fn read_small_regular_file(path: &std::path::Path, max: u64)
    -> Result<Option<Vec<u8>>, String> {
    use std::io::Read;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat {}: {}", path.display(), e)),
    };
    if !meta.is_file() {
        return Err(format!("{} bukan file reguler (symlink ditolak)",
            path.display()));
    }
    if meta.len() > max {
        return Err(format!("{} terlalu besar ({} byte, maks {})",
            path.display(), meta.len(), max));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; opts.custom_flags(0o400000); }
    let mut file = opts.open(path)
        .map_err(|e| format!("buka {}: {}", path.display(), e))?;
    // Metadata sesudah buka: file yang dibuka harus tetap reguler.
    let opened = file.metadata()
        .map_err(|e| format!("stat {}: {}", path.display(), e))?;
    if !opened.is_file() || opened.len() > max {
        return Err(format!("{} berubah saat dibaca (bukan reguler/terlalu besar)",
            path.display()));
    }
    let mut raw = Vec::new();
    file.by_ref().take(max + 1).read_to_end(&mut raw)
        .map_err(|e| format!("baca {}: {}", path.display(), e))?;
    if raw.len() as u64 > max {
        return Err(format!("{} terlalu besar (maks {} byte)", path.display(), max));
    }
    Ok(Some(raw))
}
/// Ok(None) = metadata belum ada. Err = ada tapi rusak/symlink/terlalu
/// besar (fail-closed untuk pemanggil yang tidak probe).
fn read_backup_metadata(data_dir: &str) -> Result<Option<(Value, Vec<u8>)>, String> {
    let path = backup_metadata_path(data_dir);
    match read_small_regular_file(&path, 64 * 1024)? {
        Some(raw) => {
            let value: Value = serde_json::from_slice(&raw)
                .map_err(|e| format!("metadata backup rusak: {}", e))?;
            if !value.is_object() {
                return Err("metadata backup bukan objek JSON".into());
            }
            Ok(Some((value, raw)))
        }
        None => Ok(None),
    }
}
/// Versi dari metadata hanya bila hash metadata cocok persis isi bak
/// saat ini dan versi semver persis. Metadata basi (hash beda) = None,
/// pemanggil wajib probe bak atau menolak, jangan menebak.
fn backup_metadata_version(metadata: &Value, bak_hash: &str) -> Option<String> {
    let recorded = metadata["sha256"].as_str()?;
    if recorded.len() != 64
        || !recorded.bytes().all(|b| b.is_ascii_hexdigit())
        || !ct_eq(&recorded.to_ascii_lowercase(), &bak_hash.to_ascii_lowercase()) {
        return None;
    }
    metadata["version"].as_str().map(normalize_version)
        .filter(|v| is_exact_semver(v))
}
/// Legacy = semver persis di bawah 0.9.0: binary itu tidak kenal
/// `version`/`__supervise-update` (argumen tak dikenal bisa berarti
/// serve) dan health-nya polos tanpa challenge.
fn is_legacy_version(v: &str) -> bool {
    is_exact_semver(v)
        && parse_semver(v).map(|p| p < (0, 9, 0)).unwrap_or(false)
}
fn version_bak_path(exe: &std::path::Path) -> std::path::PathBuf {
    exe.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new(".")).join("VERSION.bak")
}
/// Versi isi .bak dari VERSION.bak (ditulis install.sh/CLI saat backup
/// dibuat, sebelum metadata dashboard ada): hanya semver persis,
/// file kecil reguler anti-symlink, hanya newline akhir ditoleransi.
/// None = tidak ada/rusak/bukan semver persis (pemanggil tidak menebak
/// dari file rusak; probe aman temp atau tolak).
fn read_version_bak_file(exe: &std::path::Path) -> Option<String> {
    let raw = read_small_regular_file(&version_bak_path(exe), 128).ok()??;
    let text = String::from_utf8(raw).ok()?;
    let v = text.strip_suffix('\n').unwrap_or(&text);
    let v = v.strip_suffix('\r').unwrap_or(v);
    if is_exact_semver(v) { Some(v.to_string()) } else { None }
}
/// Versi isi bak terbukti, urutan sumber:
/// 1. metadata yang hash-nya cocok persis isi bak;
/// 2. VERSION.bak semver persis (install/CLI tidak menulis metadata,
///    jadi rollback 0.6 -> 0.9 hanya punya file ini). Versi legacy
///    (<0.9) dari file TIDAK di-probe: binary legacy menafsirkan
///    `version` sebagai serve. Versi >=0.9 di-probe aman (temp) dan
///    hasil probe menang atas file yang mungkin basi; probe gagal
///    untuk >=0.9 = Err (binary seharusnya bisa menjawab version);
/// 3. keduanya tidak ada: probe aman temp; gagal = Err, pemanggil
///    menolak 409, tidak menebak.
fn resolve_bak_version(exe: &std::path::Path, bak: &std::path::Path,
                       bak_hash: &str, data_dir: &str)
    -> Result<String, String> {
    // ELF terpotong/salah arch/ukuran tidak wajar ditolak sebelum
    // klaim metadata/VERSION.bak apa pun dinilai, termasuk legacy:
    // toleransi probe gagal untuk legacy hanya untuk binary utuh
    // arch host yang memang tidak menjawab version.
    cli::validate_executable_elf_file(bak).map_err(|e| format!(
        "binary backup bukan ELF utuh host ini ({}); klaim versi \
         backup ditolak", e))?;
    if let Some(v) = read_backup_metadata(data_dir).ok().flatten()
        .and_then(|(m, _)| backup_metadata_version(&m, bak_hash)) {
        // Hash cocok tidak membuktikan versi metadata: binary
        // di-probe aman (terisolasi temp/port bebas). Hasil probe
        // (versi isi bak sebenarnya) menang atas klaim metadata,
        // termasuk klaim legacy yang ternyata binary >=0.9.
        // Probe gagal hanya ditoleransi untuk klaim legacy (binary
        // legacy memang tidak menjawab version); klaim >=0.9 yang
        // gagal probe = Err, tidak dipercaya membabi buta.
        return match probe_binary_version(bak) {
            Ok(probed) => Ok(probed),
            Err(_) if is_legacy_version(&v) => Ok(v),
            Err(e) => Err(format!(
                "metadata backup menyebut v{} tapi probe versi backup gagal ({}); \
                 versi backup tidak bisa dibuktikan", v, e)),
        };
    }
    if let Some(v) = read_version_bak_file(exe) {
        return match probe_binary_version(bak) {
            Ok(probed) => Ok(probed),
            Err(_) if is_legacy_version(&v) => Ok(v),
            Err(e) => Err(format!(
                "VERSION.bak v{} tapi probe versi backup gagal ({}); \
                 versi backup tidak bisa dibuktikan", v, e)),
        };
    }
    probe_binary_version(bak).map_err(|e| format!(
        "metadata backup dan VERSION.bak tidak ada/tidak cocok dan \
         probe versi backup gagal ({}); versi backup tidak ditebak", e))
}
// ---------- Supervisor update/rollback ----------
// Format argumen terkunci (cli child mendecode hex UTF-8 tiap nilai, jadi
// path berisi spasi/equals aman):
//   <bak> __supervise-update old_pid=<hex> old_start=<hex> exe=<hex>
//         bak=<hex> expected_version=<hex> data_dir=<hex> port=<hex>
//         lock_token=<hex> mode=<hex> old_version=<hex>
// bak = binary backup yang dijalankan sebagai supervisor sekaligus file
// yang dipulihkan ke exe bila versi tujuan gagal verifikasi.
// old_version = versi isi bak/rolled sebenarnya (dari metadata yang
// hash-nya cocok atau probe `version`), BUKAN versi target: supervisor
// wajib memakainya sebagai expected_version + isi VERSION saat fallback
// memulihkan bak/rolled ke exe. Ini penting di jalur rollback
// disk-already, di mana bak arg adalah .rolled (isi versi berjalan
// sebelum rollback) sedangkan VERSION.bak menggambarkan file .bak.
fn hex_encode_str(s: &str) -> String { hex_bytes(s.as_bytes()) }
fn supervisor_args(old_pid: u32, old_start: u64, exe: &str, bak: &str,
                   expected_version: &str, data_dir: &str, port: u16,
                   lock_token: &str, mode: &str,
                   old_version: &str) -> Vec<String> {
    vec![
        "__supervise-update".to_string(),
        format!("old_pid={}", hex_encode_str(&old_pid.to_string())),
        format!("old_start={}", hex_encode_str(&old_start.to_string())),
        format!("exe={}", hex_encode_str(exe)),
        format!("bak={}", hex_encode_str(bak)),
        format!("expected_version={}", hex_encode_str(expected_version)),
        format!("data_dir={}", hex_encode_str(data_dir)),
        format!("port={}", hex_encode_str(&port.to_string())),
        format!("lock_token={}", hex_encode_str(lock_token)),
        format!("mode={}", hex_encode_str(mode)),
        format!("old_version={}", hex_encode_str(old_version)),
    ]
}
/// Binary yang menjalankan supervisor: bak >=0.9 kenal
/// __supervise-update, jadi dari bak seperti biasa. Bak legacy
/// (<0.9, old_version = versi isi bak) TIDAK kenal perintah itu dan
/// bisa menafsirkannya sebagai serve, jadi supervisor dijalankan
/// dari image proses berjalan saat ini (/proc/self/exe: inode versi
/// berjalan walau file exe di disk sudah diganti legacy oleh swap
/// rollback; current_exe terverifikasi hanya fallback bila /proc
/// tidak ada). Argumen exe/bak/expected/old_version tidak berubah:
/// supervisor CLI membaca mode legacy dari expected_version dan
/// memverifikasi server legacy lewat health polos.
fn supervisor_binary(bak: &std::path::Path, old_version: &str)
    -> Result<std::path::PathBuf, String> {
    if !is_legacy_version(old_version) {
        return Ok(bak.to_path_buf());
    }
    let proc_exe = std::path::Path::new("/proc/self/exe");
    if proc_exe.exists() {
        return Ok(proc_exe.to_path_buf());
    }
    std::env::current_exe()
        .map_err(|e| format!("current_exe untuk supervisor legacy: {}", e))
}
/// Spawn supervisor (dari bak, atau image berjalan bila bak legacy)
/// dan tunggu handshake:
/// DATA_DIR/update-supervisor.ready berisi lock_token persis, maks 5 detik.
/// Guard/lock pemanggil tidak dilepas sebelum fungsi ini sukses.
async fn spawn_supervisor(st: &Shared, lock_token: &str, exe: &std::path::Path,
                          bak: &std::path::Path, expected_version: &str,
                          mode: &str, old_version: &str) -> Result<(), String> {
    if !is_exact_semver(expected_version) || !is_exact_semver(old_version) {
        return Err("versi supervisor tidak semver persis, dibatalkan".into());
    }
    let ready_path = std::path::Path::new(&st.data_dir).join("update-supervisor.ready");
    // Ready basi dari operasi lama tidak boleh dianggap handshake; token
    // acak per operasi juga membuat isi basi tidak akan cocok.
    let _ = std::fs::remove_file(&ready_path);
    let args = supervisor_args(std::process::id(), st.start_time,
        &exe.to_string_lossy(), &bak.to_string_lossy(), expected_version,
        &st.data_dir, st.port, lock_token, mode, old_version);
    let supervisor = supervisor_binary(bak, old_version)?;
    let mut child = std::process::Command::new(&supervisor)
        .args(&args)
        .envs(std::env::vars())
        .env("UPDATE_RESTART", "1")
        .stdin(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn supervisor dari {}: {}",
            supervisor.display(), e))?;
    // Bunuh + tunggu (reap) supervisor gagal: kill tanpa wait
    // meninggalkan zombie dan proses bisa masih memegang lock/port.
    async fn kill_and_wait(child: &mut std::process::Child) {
        let _ = child.kill();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                _ => { let _ = child.wait(); return; }
            }
        }
    }
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    loop {
        // Ready dibaca anti-symlink + batas ukuran; isi harus token persis.
        if let Ok(Some(raw)) = read_small_regular_file(&ready_path, 4096) {
            if String::from_utf8_lossy(&raw).trim() == lock_token {
                // Supervisor tidak boleh sudah mati sesudah handshake:
                // ia harus hidup menunggu proses lama keluar.
                match child.try_wait() {
                    Ok(None) => return Ok(()),
                    Ok(Some(status)) => return Err(format!(
                        "supervisor keluar sesudah handshake ({})", status)),
                    Err(e) => {
                        kill_and_wait(&mut child).await;
                        return Err(format!("cek supervisor: {}", e));
                    }
                }
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => return Err(format!(
                "supervisor keluar sebelum handshake ({})", status)),
            Ok(None) => {}
            Err(e) => {
                kill_and_wait(&mut child).await;
                return Err(format!("cek supervisor: {}", e));
            }
        }
        if Instant::now() >= deadline {
            kill_and_wait(&mut child).await;
            return Err("supervisor tidak handshake dalam 5 detik".into());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}
struct UpdateGuard;
impl Drop for UpdateGuard {
    fn drop(&mut self) {
        UPDATE_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}
fn update_guard() -> Option<UpdateGuard> {
    if UPDATE_RUNNING.swap(true, std::sync::atomic::Ordering::SeqCst) { None }
    else { Some(UpdateGuard) }
}
static UPDATE_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Supervisor sudah mengambil alih: lock file dan guard in-memory sengaja
/// tidak dilepas (forget) supaya supervisor pemilik lock sampai selesai;
/// proses ini keluar sesudah respons terkirim.
fn finish_restart(guard: UpdateGuard, lock: cli::OperationLock) {
    std::mem::forget(guard);
    std::mem::forget(lock);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        cli::remove_pidfile_if_own();
        std::process::exit(0);
    });
}
fn is_already_latest(disk_hash: &str, target_hash: &str,
                     target_version: &str, running_version: &str) -> bool {
    disk_hash == target_hash && target_version == running_version
}
/// Validasi hasil download_verified sekali lagi di sisi main (defense in
/// depth): ELF64 little-endian aarch64 (e_machine 183), ukuran, hash
/// cocok isi, versi valid dan bukan downgrade.
/// Return versi ternormalisasi tanpa awalan v.
/// ELF64 little-endian aarch64 persis: magic, EI_CLASS=2 (64-bit),
/// EI_DATA=1 (little-endian), e_machine u16 LE di offset 18 = 183
/// (EM_AARCH64). Magic saja tidak cukup: trio arsitektur lain yang
/// hash-nya cocok tetap tidak bisa jalan di Termux arm64.
#[allow(dead_code)]
fn is_elf64_le_aarch64(bytes: &[u8]) -> bool {
    bytes.len() >= 64
        && &bytes[..4] == b"\x7fELF"
        && bytes[4] == 2
        && bytes[5] == 1
        && u16::from_le_bytes([bytes[18], bytes[19]]) == 183
}
fn validate_downloaded(downloaded: &cli::Downloaded) -> Result<String, String> {
    let version = normalize_version(&downloaded.version);
    if !is_exact_semver(&version) {
        return Err(format!("versi binary terunduh bukan semver persis: {:?}",
            strip_control(&downloaded.version)));
    }
    let Some(target) = parse_semver(&version) else {
        return Err(format!("versi binary terunduh tidak valid: {:?}",
            strip_control(&downloaded.version)));
    };
    if let Some(current) = parse_semver(VERSION) {
        if target < current {
            return Err(format!("versi repo v{} lebih lama dari v{}, downgrade ditolak",
                version, VERSION));
        }
    }
    if cli::validate_aarch64_elf_bytes(&downloaded.bytes).is_err() {
        return Err("binary baru bukan ELF64 aarch64 utuh (PT_LOAD \
                    executable + entry), update dibatalkan".into());
    }
    if downloaded.sha256.len() != 64
        || hex_bytes(&sha256(&downloaded.bytes)) != downloaded.sha256.to_ascii_lowercase() {
        return Err("hash binary terunduh tidak cocok, update dibatalkan".into());
    }
    Ok(version)
}

fn acquire_or_adopt_operation_lock(headers: &HeaderMap, op: &str)
    -> Result<cli::OperationLock, String> {
    if let Some(token) = headers.get("x-nekorouter-operation-token")
        .or_else(|| headers.get("x-nekoroute-operation-token"))
        .and_then(|v| v.to_str().ok()) {
        return cli::adopt_operation_lock(token, op);
    }
    cli::acquire_operation_lock(op)
}

/// Versi isi binary di disk secara terbukti: bila hash-nya sama dengan
/// image proses berjalan, versinya VERSION; selain itu probe `version`
/// file disk itu sendiri. Tidak pernah menebak dari versi berjalan.
fn disk_binary_version(path: &std::path::Path, bytes: &[u8])
    -> Result<String, String> {
    if let Ok(running) = std::fs::read("/proc/self/exe") {
        if hex_bytes(&sha256(&running)) == hex_bytes(&sha256(bytes)) {
            return Ok(VERSION.to_string());
        }
    }
    probe_binary_version(path)
}
async fn api_update_apply(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let Some(guard) = update_guard() else {
        return err_resp(StatusCode::CONFLICT, "update sedang berjalan".into());
    };
    let lock = match acquire_or_adopt_operation_lock(&headers, "update") {
        Ok(lock) => lock,
        Err(e) => return err_resp(StatusCode::CONFLICT, e),
    };
    api_update_apply_inner(&st, guard, lock).await
}
async fn api_update_apply_inner(st: &Shared, guard: UpdateGuard,
                                lock: cli::OperationLock) -> Response {
    let lock_token = lock.token().to_string();
    if lock_token.is_empty() {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR,
            "operation lock tanpa token, update dibatalkan".into());
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let downloaded = match cli::download_verified().await {
        Ok(d) => d,
        Err(e) => return err_resp(StatusCode::BAD_GATEWAY, e),
    };
    let target_version = match validate_downloaded(&downloaded) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::BAD_GATEWAY, e),
    };
    let target_hash = downloaded.sha256.to_ascii_lowercase();
    let current_bytes = match read_regular_binary(&exe) {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "binary disk tidak valid, operasi ditolak: {}", e)),
    };
    let disk_hash = hex_bytes(&sha256(&current_bytes));
    let bak = append_suffix(&exe, ".bak");
    if is_already_latest(&disk_hash, &target_hash, &target_version, VERSION) {
        return (StatusCode::OK, Json(json!({"ok":true,"already_latest":true,
            "version":target_version,"sha256":target_hash,
            "message":"Binary dan proses sudah versi terbaru, tidak perlu update."})))
            .into_response();
    }
    if disk_hash == target_hash {
        // Binary di disk sudah target, proses lama masih melayani versi
        // lama: jangan klaim selesai, restart terverifikasi via supervisor.
        // VERSION.bak/metadata/old_version supervisor harus versi isi
        // bak sebenarnya: metadata hash-cocok, VERSION.bak (legacy
        // tidak di-probe), atau probe aman temp. Tidak ditebak dari
        // versi berjalan; gagal = tolak, file tidak diubah.
        let bak_exists = std::fs::symlink_metadata(&bak).is_ok();
        let bak_version = if bak_exists {
            let bak_bytes = match read_regular_binary(&bak) {
                Ok(b) => b,
                Err(e) => return err_resp(StatusCode::CONFLICT, format!(
                    "binary backup tidak valid, update disk-already ditolak: {}", e)),
            };
            let bak_hash = hex_bytes(&sha256(&bak_bytes));
            let version = match resolve_bak_version(&exe, &bak, &bak_hash,
                &st.data_dir) {
                Ok(v) => v,
                Err(e) => return err_resp(StatusCode::CONFLICT, format!(
                    "{}; update ditolak, tidak menebak versi backup", e)),
            };
            // Sembuhkan metadata basi/hilang supaya konsisten isi bak.
            if let Err(e) = write_backup_metadata(&st.data_dir, &version,
                &bak_hash, &exe, &bak) {
                return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
            }
            version
        } else {
            // Belum ada bak: utamakan salinan image versi berjalan
            // (terprobe = VERSION) sebagai fallback sungguhan. Bila itu
            // tidak bisa, bak dibuat dari exe disk target dan
            // VERSION.bak jujur = target (isi bak memang target).
            match write_running_binary_copy(&bak) {
                Ok(running_bytes) => {
                    let running_hash = hex_bytes(&sha256(&running_bytes));
                    if let Err(e) = write_backup_metadata(&st.data_dir, VERSION,
                        &running_hash, &exe, &bak) {
                        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
                    }
                    VERSION.to_string()
                }
                Err(e) => {
                    eprintln!("[update] salin image berjalan untuk backup gagal ({}); \
                               backup dibuat dari binary disk target", strip_control(&e));
                    if let Err(e) = write_atomic_unique(&bak, &current_bytes, 0o755) {
                        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
                    }
                    if let Err(e) = write_backup_metadata(&st.data_dir,
                        &target_version, &target_hash, &exe, &bak) {
                        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
                    }
                    target_version.clone()
                }
            }
        };
        if let Err(e) = write_version_bak_file(&exe, &bak_version) {
            return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
        if let Err(e) = write_version_file(&exe, &target_version) {
            return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
        return match spawn_supervisor(st, &lock_token, &exe, &bak,
            &target_version, "update", &bak_version).await {
            Ok(()) => {
                finish_restart(guard, lock);
                (StatusCode::OK, Json(json!({"ok":true,"restarting":true,
                    "disk_already":true,"version":target_version,"sha256":target_hash,
                    "rollback_version":bak_version,
                    "rollback":"POST /api/update/rollback bila versi baru bermasalah"})))
                    .into_response()
            }
            Err(e) => {
                // Exe disk tetap target dan VERSION tetap target (invarian
                // VERSION = isi exe disk, VERSION.bak = isi bak); server
                // lama tetap jalan. Jangan downgrade exe dari bak hanya
                // karena supervisor gagal spawn.
                let _ = write_version_file(&exe, &target_version);
                let _ = write_version_bak_file(&exe, &bak_version);
                err_resp(StatusCode::INTERNAL_SERVER_ERROR, format!(
                    "supervisor gagal: {}. Server lama tetap jalan, binary disk \
                     sudah v{}; coba update lagi atau restart manual", e, target_version))
            }
        };
    }
    // Jalur normal: backup dulu (fsync), metadata, replace atomik, VERSION.
    // Isi bak adalah exe disk saat ini, yang bisa beda dari versi
    // berjalan: versinya dibuktikan (hash image berjalan/probe), dan
    // target di bawah versi disk ditolak sebagai downgrade disk.
    let disk_version = match disk_binary_version(&exe, &current_bytes) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "versi binary disk tidak bisa dibuktikan ({}); update ditolak", e)),
    };
    if parse_semver(&disk_version) > parse_semver(&target_version) {
        return err_resp(StatusCode::CONFLICT, format!(
            "binary disk v{} lebih baru dari target v{}; downgrade ditolak",
            disk_version, target_version));
    }
    if let Err(e) = write_atomic_unique(&bak, &current_bytes, 0o755) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR,
            format!("backup binary lama gagal: {}", e));
    }
    if let Err(e) = write_backup_metadata(&st.data_dir, &disk_version,
        &disk_hash, &exe, &bak) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = write_version_bak_file(&exe, &disk_version) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = write_atomic_unique(&exe, &downloaded.bytes, 0o755) {
        let _ = write_version_file(&exe, &disk_version);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR,
            format!("ganti binary gagal: {}", e));
    }
    if let Err(e) = write_version_file(&exe, &target_version) {
        let _ = write_atomic_unique(&exe, &current_bytes, 0o755);
        let _ = write_version_file(&exe, &disk_version);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match spawn_supervisor(st, &lock_token, &exe, &bak, &target_version,
        "update", &disk_version).await {
        Ok(()) => {
            finish_restart(guard, lock);
            (StatusCode::OK, Json(json!({"ok":true,"restarting":true,
                "version":target_version,"sha256":target_hash,
                "rollback":"POST /api/update/rollback bila versi baru bermasalah"})))
                .into_response()
        }
        Err(e) => {
            let restore = read_regular_binary(&bak)
                .and_then(|bytes| write_atomic_unique(&exe, &bytes, 0o755));
            let _ = write_version_file(&exe, &disk_version);
            let _ = write_version_bak_file(&exe, &disk_version);
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, format!(
                "supervisor gagal: {}. Binary dipulihkan dari backup: {}, server lama tetap jalan",
                e, restore.map(|_| "ok".to_string()).unwrap_or_else(|err| err)))
        }
    }
}

/// Baca binary reguler (bukan symlink) dengan batas ukuran dan cek ELF.
/// Dipakai untuk bak/rolled sebelum hash/probe/supervisor: symlink ke
/// file lain tidak pernah dieksekusi atau dianggap backup.
fn read_regular_binary(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("stat {}: {}", path.display(), e))?;
    if !meta.is_file() {
        return Err(format!("{} bukan file reguler (symlink ditolak)",
            path.display()));
    }
    if meta.len() < 1024 * 1024 || meta.len() > 256 * 1024 * 1024 {
        return Err(format!("{} ukuran binary tidak wajar ({} byte)",
            path.display(), meta.len()));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("baca {}: {}", path.display(), e))?;
    if bytes.len() as u64 != meta.len() {
        return Err(format!("{} berubah saat dibaca", path.display()));
    }
    // Header/ukuran/arch/segment utuh, bukan magic saja: ELF
    // terpotong atau arch lain ditolak walau ukurannya besar.
    cli::validate_executable_elf_bytes(&bytes).map_err(|e| format!(
        "{} bukan binary ELF utuh host ini ({})", path.display(), e))?;
    Ok(bytes)
}
/// Probe versi binary AMAN terhadap binary legacy: file reguler ELF
/// executable, env_clear (key lokal tidak diteruskan), DATA_DIR dan
/// HOME folder temp unik sekali pakai, PORT bebas hasil bind-drop
/// 127.0.0.1:0, cwd temp, timeout 3 detik kill+wait. Binary legacy
/// yang menafsirkan `version` sebagai serve hanya init DB/bind di
/// temp+port bebas itu, tidak menyentuh DATA_DIR/PORT asli; output
/// bukan semver persis (banner serve) atau timeout = probe gagal
/// bersih. Temp selalu dibersihkan. Gagal = Err, tidak menebak.
fn probe_binary_version(path: &std::path::Path) -> Result<String, String> {
    let _ = read_regular_binary(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path).map(|m| m.permissions().mode())
            .unwrap_or(0);
        if mode & 0o111 == 0 {
            return Err(format!("{} tidak executable, probe versi ditolak",
                path.display()));
        }
    }
    // Folder temp unik O_EXCL-ish (create_dir gagal bila sudah ada).
    // Basis: temp_dir, fallback HOME (Termux tanpa TMPDIR: /tmp
    // mungkin tidak ada). Isi tetap subfolder unik sekali pakai.
    let mut bases = vec![std::env::temp_dir()];
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() { bases.push(std::path::PathBuf::from(home)); }
    }
    let mut temp: Option<std::path::PathBuf> = None;
    let mut last_err = String::new();
    'outer: for base in &bases {
        for _ in 0..8 {
            let cand = base.join(format!("9rt-probe-{}-{}",
                std::process::id(), hex_bytes(&urandom_bytes(8))));
            match std::fs::create_dir(&cand) {
                Ok(()) => { temp = Some(cand); break 'outer; }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => { last_err = e.to_string(); break; }
            }
        }
    }
    let temp = temp.ok_or_else(|| format!(
        "buat folder temp probe gagal: {}", last_err))?;
    let result = probe_binary_version_in(path, &temp);
    let _ = std::fs::remove_dir_all(&temp);
    result
}
fn probe_binary_version_in(path: &std::path::Path, temp: &std::path::Path)
    -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(temp,
            std::fs::Permissions::from_mode(0o700));
    }
    let data_dir = temp.join("data");
    let home = temp.join("home");
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("buat DATA_DIR temp probe: {}", e))?;
    std::fs::create_dir_all(&home)
        .map_err(|e| format!("buat HOME temp probe: {}", e))?;
    // Port bebas: bind 127.0.0.1:0, ambil nomornya, lepas. Legacy
    // serve (bila terjadi) bind port ini, bukan port asli; balapan
    // rebut port hanya membuat probe gagal bersih, bukan menyentuh
    // instance asli.
    let free_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("cari port bebas probe: {}", e))?;
    let mut child = std::process::Command::new(path)
        .arg("version")
        .env_clear()
        .env("DATA_DIR", &data_dir)
        .env("PORT", free_port.to_string())
        .env("HOME", &home)
        .env("TMPDIR", temp)
        .current_dir(temp)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn().map_err(|e| format!("jalankan {} untuk cek versi: {}",
            path.display(), e))?;
    let deadline = Instant::now() + std::time::Duration::from_secs(3);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cek versi binary timeout (binary mungkin \
                            legacy yang serve, bukan menjawab version)".into());
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("cek versi binary: {}", e));
            }
        }
    };
    let output = child.wait_with_output()
        .map_err(|e| format!("baca versi binary: {}", e))?;
    if !status.success() || output.stdout.len() > 128 {
        return Err("probe versi binary gagal, versi tidak bisa ditentukan".into());
    }
    let version = normalize_version(
        &String::from_utf8_lossy(&output.stdout).trim().to_string());
    if !is_exact_semver(&version) {
        return Err("versi binary tidak bisa ditentukan, operasi ditolak".into());
    }
    Ok(version)
}
/// Salin image proses berjalan (/proc/self/exe; sesudah exe di disk
/// diganti via rename, ini inode lama versi berjalan) ke dest dan
/// buktikan probe-nya = VERSION. Dipakai jalur disk-already supaya
/// fallback supervisor benar-benar versi berjalan, bukan target disk.
/// Gagal/mismatch = Err dan dest dibersihkan.
fn write_running_binary_copy(dest: &std::path::Path)
    -> Result<Vec<u8>, String> {
    let bytes = std::fs::read("/proc/self/exe")
        .map_err(|e| format!("baca image proses berjalan: {}", e))?;
    cli::validate_executable_elf_bytes(&bytes).map_err(|e| format!(
        "image proses berjalan bukan binary ELF utuh host ini ({})", e))?;
    write_atomic_unique(dest, &bytes, 0o755)?;
    match probe_binary_version(dest) {
        Ok(v) if v == VERSION => Ok(bytes),
        Ok(v) => {
            let _ = std::fs::remove_file(dest);
            Err(format!("image proses berjalan probe v{} != versi berjalan v{}",
                v, VERSION))
        }
        Err(e) => {
            let _ = std::fs::remove_file(dest);
            Err(e)
        }
    }
}
async fn api_update_rollback(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    let Some(guard) = update_guard() else {
        return err_resp(StatusCode::CONFLICT, "update sedang berjalan".into());
    };
    let lock = match acquire_or_adopt_operation_lock(&headers, "rollback") {
        Ok(lock) => lock,
        Err(e) => return err_resp(StatusCode::CONFLICT, e),
    };
    api_update_rollback_inner(&st, guard, lock).await
}
async fn api_update_rollback_inner(st: &Shared, guard: UpdateGuard,
                                   lock: cli::OperationLock) -> Response {
    let lock_token = lock.token().to_string();
    if lock_token.is_empty() {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR,
            "operation lock tanpa token, rollback dibatalkan".into());
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let bak = append_suffix(&exe, ".bak");
    if std::fs::symlink_metadata(&bak).is_err() {
        return err_resp(StatusCode::NOT_FOUND,
            "tidak ada binary backup untuk rollback".into());
    }
    let bak_bytes = match read_regular_binary(&bak) {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "binary backup tidak valid, rollback ditolak: {}", e)),
    };
    let bak_hash = hex_bytes(&sha256(&bak_bytes));
    // Expected rollback: metadata hash-cocok, else VERSION.bak
    // semver persis (install/CLI tidak menulis metadata; legacy
    // <0.9 dari VERSION.bak tidak di-probe), else probe aman temp.
    // Gagal = 409 jelas, tidak menebak versi backup.
    let expected_version = match resolve_bak_version(&exe, &bak, &bak_hash,
        &st.data_dir) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "{}; rollback ditolak", e)),
    };
    let current_bytes = match read_regular_binary(&exe) {
        Ok(b) => b,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "binary disk tidak valid, operasi ditolak: {}", e)),
    };
    let disk_hash = hex_bytes(&sha256(&current_bytes));
    if bak_hash == disk_hash {
        // Sembuhkan metadata/VERSION/VERSION.bak supaya konsisten:
        // VERSION = isi exe disk (= bak), VERSION.bak = isi bak.
        let _ = write_backup_metadata(&st.data_dir, &expected_version,
            &bak_hash, &exe, &bak);
        let _ = write_version_bak_file(&exe, &expected_version);
        let _ = write_version_file(&exe, &expected_version);
        if expected_version == VERSION {
            return (StatusCode::OK, Json(json!({"ok":true,"already_rolled_back":true,
                "version":expected_version,
                "message":"Binary dan proses sudah versi backup."}))).into_response();
        }
        // Disk sudah versi backup, proses masih versi lain: restart saja
        // terverifikasi. Supervisor jalan dari .rolled berisi salinan
        // image versi berjalan (terprobe = VERSION) supaya fallback
        // supervisor memulihkan versi berjalan, bukan target rollback
        // lagi. VERSION.bak selama operasi supervisor = versi isi
        // .rolled sebenarnya (supervisor membaca VERSION.bak untuk
        // expected rollback), bukan target; metadata tetap
        // menggambarkan file .bak. Bila salinan berjalan tidak bisa
        // dibuktikan, .rolled dibuat dari disk dan VERSION.bak/
        // old_version jujur = expected (isi .rolled memang expected).
        let rolled = append_suffix(&exe, ".rolled");
        let rolled_version = match write_running_binary_copy(&rolled) {
            Ok(_) => VERSION.to_string(),
            Err(e) => {
                eprintln!("[rollback] salin image berjalan untuk .rolled gagal ({}); \
                           .rolled dibuat dari binary disk", strip_control(&e));
                if let Err(e) = write_atomic_unique(&rolled, &current_bytes, 0o755) {
                    return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
                }
                expected_version.clone()
            }
        };
        if let Err(e) = write_version_bak_file(&exe, &rolled_version) {
            let _ = std::fs::remove_file(&rolled);
            let _ = write_version_bak_file(&exe, &expected_version);
            return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
        }
        return match spawn_supervisor(st, &lock_token, &exe, &rolled,
            &expected_version, "rollback", &rolled_version).await {
            Ok(()) => {
                finish_restart(guard, lock);
                (StatusCode::OK, Json(json!({"ok":true,"restarting":true,
                    "disk_already":true,"version":expected_version,
                    "fallback_version":rolled_version}))).into_response()
            }
            Err(e) => {
                let _ = std::fs::remove_file(&rolled);
                let _ = write_version_file(&exe, &expected_version);
                let _ = write_version_bak_file(&exe, &expected_version);
                err_resp(StatusCode::INTERNAL_SERVER_ERROR, format!(
                    "supervisor gagal: {}. Server lama tetap jalan, binary disk \
                     sudah v{}", e, expected_version))
            }
        };
    }
    // Swap exe <-> bak: sesudah swap bak berisi exe disk sekarang.
    // Versi isi disk itu dibuktikan (hash image berjalan/probe), bukan
    // ditebak sama dengan versi berjalan; VERSION.bak/metadata/
    // old_version supervisor memakai versi disk sebenarnya itu.
    let disk_version = match disk_binary_version(&exe, &current_bytes) {
        Ok(v) => v,
        Err(e) => return err_resp(StatusCode::CONFLICT, format!(
            "versi binary disk tidak bisa dibuktikan ({}); rollback ditolak", e)),
    };
    let restore_all = |st: &Shared| -> Result<(), String> {
        write_atomic_unique(&exe, &current_bytes, 0o755)?;
        write_atomic_unique(&bak, &bak_bytes, 0o755)?;
        write_version_bak_file(&exe, &expected_version)?;
        write_version_file(&exe, &disk_version)?;
        write_backup_metadata(&st.data_dir, &expected_version,
            &bak_hash, &exe, &bak)
    };
    if let Err(e) = write_atomic_unique(&exe, &bak_bytes, 0o755) {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR,
            format!("ganti binary rollback gagal: {}", e));
    }
    if let Err(e) = write_atomic_unique(&bak, &current_bytes, 0o755) {
        let _ = write_atomic_unique(&exe, &current_bytes, 0o755);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = write_version_file(&exe, &expected_version) {
        let _ = restore_all(st);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = write_version_bak_file(&exe, &disk_version) {
        let _ = restore_all(st);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if let Err(e) = write_backup_metadata(&st.data_dir, &disk_version,
        &disk_hash, &exe, &bak) {
        let _ = restore_all(st);
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    match spawn_supervisor(st, &lock_token, &exe, &bak,
        &expected_version, "rollback", &disk_version).await {
        Ok(()) => {
            finish_restart(guard, lock);
            (StatusCode::OK, Json(json!({"ok":true,"restarting":true,
                "version":expected_version}))).into_response()
        }
        Err(e) => {
            let restore = restore_all(st);
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, format!(
                "supervisor gagal: {}. File dipulihkan: {}, server lama tetap jalan",
                e, restore.map(|_| "ok".to_string()).unwrap_or_else(|err| err)))
        }
    }
}

async fn api_server_stop(State(st): State<Shared>, headers: HeaderMap) -> Response {
    if let Some(r) = check_auth_response(&st, &headers) { return r; }
    // Guard in-memory dulu: update/rollback yang sedang berjalan di
    // proses ini memegang guard, stop ditolak 409 dan tidak membunuh
    // proses di tengah update. Guard yang kita ambil juga mencegah
    // update baru mulai sesudah cek ini.
    let Some(guard) = update_guard() else {
        return err_resp(StatusCode::CONFLICT,
            "update/rollback sedang berjalan; stop ditolak sampai selesai".into());
    };
    // Operation lock bersama: adopt bila CLI stop meneruskan tokennya,
    // selain itu acquire. Lock aktif milik update/install/operasi lain
    // = 409. Lock stale (pemilik mati) direbut protokol cli.
    let lock = match acquire_or_adopt_operation_lock(&headers, "stop") {
        Ok(lock) => lock,
        Err(e) => return err_resp(StatusCode::CONFLICT, e),
    };
    // Guard+lock sengaja tidak dilepas (forget): proses exit sesudah
    // respons, lock tertinggal dengan pid mati dan boleh direbut
    // protokol operation lock (stale) oleh operasi berikutnya.
    std::mem::forget(guard);
    std::mem::forget(lock);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        cli::remove_pidfile_if_own();
        std::process::exit(0);
    });
    (StatusCode::OK, Json(json!({"ok":true,"stopping":true}))).into_response()
}

fn build_router(state: Shared) -> Router {
    let mut router = Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/responses", post(responses))
        .route("/v1/messages", post(messages))
        .route("/v1/models", get(list_models))
        .route("/v1/models/*id", get(get_model))
        .route("/v1/embeddings", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "embeddings").await }))
        .route("/v1/images/generations", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "images/generations").await }))
        .route("/v1/audio/speech", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "audio/speech").await }))
        .route("/v1/audio/transcriptions", post(media_transcriptions))
        .route("/v1/search", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "search").await }))
        .route("/api/status", get(api_status))
        .route("/api/models", get(api_models))
        .route("/api/custom-providers", get(api_list_custom).post(api_add_custom))
        .route("/api/custom-providers/test", post(api_test_custom))
        .route("/api/custom-providers/fetch-models", post(api_test_custom))
        .route("/api/custom-providers/:id", put(api_update_custom).delete(api_del_custom))
        .route("/api/combos", get(api_list_combos).post(api_add_combo))
        .route("/api/combos/:id", delete(api_del_combo))
        .route("/api/usage", get(api_usage))
        .route("/api/settings", get(api_get_settings).put(api_put_settings))
        .route("/api/pool", get(api_pool))
        .route("/api/pool/bulk", post(api_pool_bulk_action))
        .route("/api/pool/:owner/keys", post(api_pool_add))
        .route("/api/pool/:owner/keys/bulk", post(api_pool_bulk))
        .route("/api/pool/:owner/settings", put(api_pool_settings))
        .route("/api/pool/:owner/test-all", post(api_pool_test_all))
        .route("/api/pool/keys/:id", put(api_pool_edit).delete(api_pool_delete))
        .route("/api/pool/keys/:id/wake", post(api_pool_wake))
        .route("/api/pool/keys/:id/reveal", get(api_pool_reveal))
        .route("/api/pool/keys/:id/test", post(api_pool_test_one))
        .route("/api/pool/keys/:id/move", post(api_pool_move))
        .route("/api/backups", get(api_backups_list).post(api_backups_create))
        .route("/api/backups/restore", post(api_backups_restore))
        .route("/api/search", get(api_search))
        .route("/api/encryption/status", get(api_encryption_status))
        .route("/api/migrate-decrypt", post(api_migrate_decrypt))
        .route("/api/quota", get(api_quota))
        .route("/api/quota/refresh", post(api_quota_refresh))
        .route("/api/gateway-keys", get(api_gateway_keys).post(api_gateway_create))
        .route("/api/gateway-keys/:id", put(api_gateway_update).delete(api_gateway_delete))
        .route("/api/gateway-keys/:id/pause", post(api_gateway_pause))
        .route("/api/gateway-keys/:id/reveal", get(api_gateway_reveal))
        .route("/api/usage/analytics", get(api_usage_analytics))
        .route("/api/pricing", put(api_put_pricing))
        .route("/api/health", get(api_health))
        .route("/api/health/check-all", post(api_health_check_all))
        .route("/api/logs", get(api_logs).delete(api_logs_clear))
        .route("/api/alerts/dismiss", post(api_alert_dismiss))
        .route("/api/alerts/reset", post(api_alert_reset))
        .route("/api/update/check", get(api_update_check))
        .route("/api/update/apply", post(api_update_apply))
        .route("/api/update/rollback", post(api_update_rollback))
        .route("/api/server/stop", post(api_server_stop))
        .route("/v1/videos/generations", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "videos/generations").await }))
        .route("/v1/videos", post(|State(st): State<Shared>, h: HeaderMap, Json(b): Json<Value>| async move { media_proxy(&st, &h, b, "videos").await }))
        .route("/v1/audio/voices", get(|State(st): State<Shared>, h: HeaderMap, axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
            let model = q.get("model").or_else(|| q.get("provider")).cloned().unwrap_or_default();
            media_proxy(&st, &h, json!({"model": model}), "audio/voices").await }))
        .route("/v1/web/fetch", post(web_fetch))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/responses/compact", post(compact_context))
        .route("/mcp", post(mcp_handler));
    for path in ["/", "/dashboard", "/model", "/models", "/providers", "/provider",
                 "/quota", "/kuota", "/pool", "/pool-key", "/gateway", "/key-gateway",
                 "/custom", "/combos", "/combo", "/usage", "/logs", "/log",
                 "/settings", "/atur", "/status", "/playground", "/backup",
                 "/backups", "/search"] {
        router = router.route(path, get(dashboard_handler));
    }
    router
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(axum::middleware::from_fn(security_middleware))
        .with_state(state)
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(300))
        .redirect(reqwest::redirect::Policy::none())
        .build().expect("http client")
}

// ---------- Serve foreground: satu instance per DATA_DIR ----------
// Sebelum bind/tulis pidfile/DB: tolak bila instance DATA_DIR yang sama
// masih jalan (pidfile terverifikasi /proc), ada pendengar asing di
// port loopback terpilih, atau operation lock aktif milik operasi lain
// (update/install/restart/stop/supervisor). Spawn sah oleh pemilik lock
// (restart/supervisor/install menjalankan serve sebagai keturunan
// proses pemilik lock) diizinkan; start manual dari shell lain ditolak.
// .serve.lock (mkdir atomik + owner.json) dipegang selama server hidup
// supaya dua serve bersamaan (port beda, DATA_DIR sama) tidak saling
// menimpa pidfile; lock pemilik mati/PID-reuse boleh direbut.
fn is_shared_storage_path(path: &std::path::Path) -> bool {
    // Batas komponen: /sdcard2 bukan shared, /sdcard/... iya.
    ["/storage/emulated", "/sdcard", "/storage/self", "/mnt/sdcard"]
        .iter().any(|p| path == std::path::Path::new(p)
            || path.starts_with(format!("{}/", p)))
}
/// Canonicalize sebaik mungkin walau path belum ada: ancestor terdalam
/// yang ada di-canonicalize (symlink terselesaikan), sisa komponen
/// ditempel leksikal (. dan .. diproses). Untuk cek shared storage
/// sebelum DATA_DIR dibuat.
fn canonicalize_lenient(path: &std::path::Path) -> std::path::PathBuf {
    let abs = if path.is_absolute() { path.to_path_buf() } else {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"))
            .join(path)
    };
    let mut ancestor = abs.as_path();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(ancestor) {
            let mut out = canon;
            for comp in rest.iter().rev() {
                if comp == ".." { out.pop(); }
                else if comp != "." { out.push(comp); }
            }
            return out;
        }
        match ancestor.file_name() {
            Some(name) => {
                rest.push(name.to_os_string());
                ancestor = ancestor.parent().unwrap_or(std::path::Path::new("/"));
            }
            None => return abs,
        }
    }
}
/// (state, ppid, start_time) dari /proc/<pid>/stat. comm bisa berisi
/// spasi/kurung: token sesudah ") " terakhir adalah field 3 dst.
fn proc_stat_fields(pid: u32) -> Option<(char, u32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    let rest = stat.rsplit(") ").next()?;
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    let state = tokens.first()?.chars().next()?;
    let ppid: u32 = tokens.get(1)?.parse().ok()?;
    let start: u64 = tokens.get(19)?.parse().ok()?;
    Some((state, ppid, start))
}
fn proc_exe_string(pid: u32) -> Option<String> {
    let target = std::fs::read_link(format!("/proc/{}/exe", pid)).ok()?;
    let s = target.to_string_lossy().into_owned();
    Some(s.strip_suffix(" (deleted)").unwrap_or(&s).to_string())
}
fn proc_argv(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    let argv: Vec<String> = raw.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned()).collect();
    if argv.is_empty() { None } else { Some(argv) }
}
fn tcp_table_has_listener(text: &str, port: u16) -> bool {
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 || f[3] != "0A" { continue; }
        let Some((ip, phex)) = f[1].split_once(':') else { continue };
        if u16::from_str_radix(phex, 16).ok() != Some(port) { continue; }
        // Loopback/wildcard v4 dan v6 (::1 dalam format /proc/net/tcp6).
        if matches!(ip, "0100007F" | "00000000"
            | "00000000000000000000000001000000"
            | "00000000000000000000000000000000") {
            return true;
        }
    }
    false
}
fn port_has_loopback_listener(port: u16) -> bool {
    ["/proc/net/tcp", "/proc/net/tcp6"].iter().any(|path| {
        std::fs::read_to_string(path)
            .map(|t| tcp_table_has_listener(&t, port)).unwrap_or(false)
    })
}
#[allow(dead_code)]
struct ServePidfile {
    pid: u32, port: u16, data_dir: Option<String>,
    exe: Option<String>, start_time: Option<u64>, legacy: bool,
}
fn parse_serve_pidfile(text: &str) -> Result<ServePidfile, String> {
    let t = text.trim();
    if t.contains('\n') || t.contains('\r') {
        return Err("pidfile harus satu baris".into());
    }
    if t.starts_with('{') {
        let v: Value = serde_json::from_str(t)
            .map_err(|e| format!("pidfile JSON tidak valid: {}", e))?;
        let obj = v.as_object().ok_or("pidfile bukan objek JSON")?;
        let want = ["pid", "port", "data_dir", "exe", "start_time", "version"];
        if obj.len() != want.len() || !want.iter().all(|k| obj.contains_key(*k)) {
            return Err("pidfile JSON field tidak persis \
                        {pid,port,data_dir,exe,start_time,version}".into());
        }
        let pid = obj["pid"].as_u64()
            .filter(|n| *n >= 1 && *n <= u32::MAX as u64)
            .ok_or("pidfile pid tidak valid")? as u32;
        let port = obj["port"].as_u64().filter(|n| (1..=65535).contains(n))
            .ok_or("pidfile port tidak valid")? as u16;
        let data_dir = obj["data_dir"].as_str()
            .filter(|s| s.starts_with('/') && !s.chars().any(|c| c.is_control()))
            .ok_or("pidfile data_dir tidak valid")?.to_string();
        let exe = obj["exe"].as_str()
            .filter(|s| s.starts_with('/') && !s.chars().any(|c| c.is_control()))
            .ok_or("pidfile exe tidak valid")?.to_string();
        let start_time: u64 = obj["start_time"].as_str()
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok())
            .ok_or("pidfile start_time tidak valid")?;
        if !is_exact_semver(obj["version"].as_str().unwrap_or("")) {
            return Err("pidfile version tidak valid".into());
        }
        Ok(ServePidfile { pid, port, data_dir: Some(data_dir),
            exe: Some(exe), start_time: Some(start_time), legacy: false })
    } else {
        let parts: Vec<&str> = t.split_whitespace().collect();
        if parts.len() != 2 { return Err("pidfile format tidak dikenal".into()); }
        let pid: u32 = parts[0].parse().map_err(|_| "pidfile lama pid tidak valid")?;
        let port: u16 = parts[1].parse().map_err(|_| "pidfile lama port tidak valid")?;
        if pid == 0 || port == 0 { return Err("pidfile lama pid/port nol".into()); }
        Ok(ServePidfile { pid, port, data_dir: None, exe: None,
            start_time: None, legacy: true })
    }
}
/// Owner lock generik (.operation.lock/.serve.lock): (pid,start,op,token).
fn read_lock_owner_json(lock_dir: &std::path::Path)
    -> Option<(u32, u64, String, String)> {
    let raw = read_small_regular_file(&lock_dir.join("owner.json"), 8192)
        .ok().flatten()?;
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let pid = v["pid"].as_u64()
        .filter(|n| *n >= 1 && *n <= u32::MAX as u64)? as u32;
    let start: u64 = v["start_time"].as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse().ok())?;
    let op = v["op"].as_str()
        .filter(|s| !s.is_empty() && s.len() <= 64
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))?
        .to_string();
    let token = v["token"].as_str()
        .filter(|s| (16..=128).contains(&s.len())
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))?
        .to_string();
    Some((pid, start, op, token))
}
fn lock_dir_age_secs(lock_dir: &std::path::Path) -> u64 {
    std::fs::symlink_metadata(lock_dir).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0)
}
/// Pemilik lock masih hidup dengan identitas persis (pid+start+exe bila
/// exe owner tercatat)? Zombie/mati/start beda = stale.
fn lock_owner_alive(pid: u32, start: u64) -> bool {
    match proc_stat_fields(pid) {
        Some((state, _, proc_start)) => {
            state != 'Z' && state != 'X' && state != 'x' && proc_start == start
        }
        None => false,
    }
}
fn ancestor_is(pid: u32, start: u64) -> bool {
    let mut cur = std::process::id();
    for _ in 0..16 {
        let Some((_, ppid, _)) = proc_stat_fields(cur) else { return false };
        if ppid <= 1 { return false; }
        if ppid == pid {
            return proc_stat_fields(ppid)
                .map(|(_, _, s)| s == start).unwrap_or(false);
        }
        cur = ppid;
    }
    false
}
fn check_operation_lock_for_serve(data_dir: &str) -> Result<(), String> {
    let lock_dir = std::path::Path::new(data_dir).join(".operation.lock");
    let meta = match std::fs::symlink_metadata(&lock_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("stat operation lock: {}", e)),
    };
    if !meta.is_dir() {
        return Err("operation lock bukan direktori (symlink/file); \
                    start manual ditolak, periksa DATA_DIR".into());
    }
    match read_lock_owner_json(&lock_dir) {
        Some((pid, start, op, _token)) => {
            if !lock_owner_alive(pid, start) { return Ok(()); } // stale
            if ancestor_is(pid, start) { return Ok(()); } // spawn sah pemilik lock
            Err(format!(
                "operasi '{}' sedang berjalan (pid {}); start manual ditolak \
                 sampai operasi selesai", strip_control(&op), pid))
        }
        None => {
            if lock_dir_age_secs(&lock_dir) >= 30 { Ok(()) } else {
                Err("operation lock ada tapi owner belum terbaca \
                     (operasi lain baru mulai?); start manual ditolak, \
                     coba lagi sebentar".into())
            }
        }
    }
}
fn check_pidfile_and_listener_for_serve(data_dir: &str, port: u16)
    -> Result<(), String> {
    let pid_path = std::path::Path::new(data_dir).join("server.pid");
    let raw = read_small_regular_file(&pid_path, 8192)
        .map_err(|e| format!("{}; start ditolak, pidfile tidak ditimpa", e))?;
    if let Some(raw) = raw {
        let text = String::from_utf8(raw)
            .map_err(|_| "pidfile bukan UTF-8; start ditolak".to_string())?;
        let pf = parse_serve_pidfile(&text)
            .map_err(|e| format!("{}; start ditolak, pidfile tidak ditimpa", e))?;
        if let Some(d) = &pf.data_dir {
            if d != data_dir {
                return Err(format!(
                    "pidfile di DATA_DIR ini milik instance {} (bukan {}); \
                     start ditolak, pidfile tidak ditimpa",
                    strip_control(d), strip_control(data_dir)));
            }
        }
        // Pidfile menunjuk pid kita sendiri = stale hasil PID reuse
        // (proses ini belum bind/tulis pidfile), bukan server lain.
        let alive_identity = if pf.pid == std::process::id() {
            false
        } else { match proc_stat_fields(pf.pid) {
            None => false, // mati: pidfile stale
            Some((state, _, _)) if matches!(state, 'Z' | 'X' | 'x') => false,
            Some((_, _, proc_start)) => {
                if let Some(want) = pf.start_time {
                    if want != proc_start {
                        false // PID reuse: server lama sudah mati
                    } else {
                        // Identitas persis: exe+argv harus server.
                        let proc_exe = proc_exe_string(pf.pid).ok_or_else(|| format!(
                            "tidak bisa membaca /proc/{}/exe; identitas pidfile \
                             tidak terverifikasi, start ditolak", pf.pid))?;
                        if let Some(want_exe) = &pf.exe {
                            if &proc_exe != want_exe {
                                return Err(format!(
                                    "exe pid {} tidak cocok pidfile; start ditolak, \
                                     proses tidak disentuh", pf.pid));
                            }
                        }
                        let argv = proc_argv(pf.pid).ok_or_else(|| format!(
                            "tidak bisa membaca cmdline pid {}; start ditolak", pf.pid))?;
                        if !(argv.len() == 1
                            || (argv.len() == 2 && argv[1] == "serve")) {
                            return Err(format!(
                                "argv pid {} bukan server persis; start ditolak, \
                                 proses tidak disentuh", pf.pid));
                        }
                        true
                    }
                } else {
                    // Pidfile lama tanpa start_time: hanya dianggap jalan
                    // bila exe gateway + argv server; selain itu stale.
                    let base = proc_exe_string(pf.pid)
                        .and_then(|e| std::path::Path::new(&e).file_name()
                            .map(|n| n.to_string_lossy().into_owned()))
                        .unwrap_or_default();
                    let argv = proc_argv(pf.pid).unwrap_or_default();
                    (base == "nekorouter" || base == "9router-termux" || base == "router9-termux")
                        && (argv.len() == 1
                            || (argv.len() == 2 && argv[1] == "serve"))
                }
            }
        } };
        if alive_identity {
            return Err(format!(
                "server instance DATA_DIR ini sudah jalan (pid {}, port {}); \
                 start kedua ditolak, pidfile tidak ditimpa", pf.pid, pf.port));
        }
    }
    if port_has_loopback_listener(port) {
        return Err(format!(
            "port 127.0.0.1:{} sudah didengarkan proses lain; start ditolak, \
             pendengar asing tidak disentuh dan port tidak direbut", port));
    }
    Ok(())
}
struct ServeClaim { dir: String, token: String }
impl Drop for ServeClaim {
    fn drop(&mut self) {
        let lock_dir = std::path::Path::new(&self.dir).join(".serve.lock");
        if let Some((pid, start, _op, token)) = read_lock_owner_json(&lock_dir) {
            if pid == std::process::id() && start == proc_self_start_time()
                && ct_eq(&token, &self.token) {
                let _ = std::fs::remove_file(lock_dir.join("owner.json"));
                let _ = std::fs::remove_dir(&lock_dir);
                let _ = fsync_dir(std::path::Path::new(&self.dir));
            }
        }
    }
}
fn acquire_serve_claim(data_dir: &str) -> Result<ServeClaim, String> {
    let lock_dir = std::path::Path::new(data_dir).join(".serve.lock");
    let token = hex_bytes(&urandom_bytes(16));
    for _ in 0..8 {
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => {
                #[cfg(unix)]
                { use std::os::unix::fs::PermissionsExt;
                  let _ = std::fs::set_permissions(&lock_dir,
                      std::fs::Permissions::from_mode(0o700)); }
                let exe = std::env::current_exe()
                    .and_then(|e| std::fs::canonicalize(&e))
                    .map(|e| e.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "/unknown".into());
                let body = json!({
                    "pid": std::process::id(),
                    "start_time": proc_self_start_time().to_string(),
                    "exe": exe, "op": "serve", "created": now_secs(),
                    "token": token,
                }).to_string() + "\n";
                if let Err(e) = write_atomic_unique(
                    &lock_dir.join("owner.json"), body.as_bytes(), 0o600) {
                    let _ = std::fs::remove_dir(&lock_dir);
                    return Err(e);
                }
                let _ = fsync_dir(std::path::Path::new(data_dir));
                return Ok(ServeClaim { dir: data_dir.to_string(), token });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("buat serve lock: {}", e)),
        }
        // Lock ada: pemilik hidup = instance lain jalan, tolak. Mati/
        // PID-reuse/unreadable tua = stale, rebut via rename atomik.
        let observed = read_lock_owner_json(&lock_dir);
        let stale = match &observed {
            Some((pid, start, _op, _t)) => !lock_owner_alive(*pid, *start),
            None => lock_dir_age_secs(&lock_dir) >= 30,
        };
        if !stale {
            return Err(match &observed {
                Some((pid, _, _, _)) => format!(
                    "server instance DATA_DIR ini sudah jalan (serve lock pid {}); \
                     start kedua ditolak", pid),
                None => "serve lock ada tapi owner belum terbaca \
                         (instance lain baru mulai?); start ditolak, \
                         coba lagi sebentar".into(),
            });
        }
        let stale_path = std::path::Path::new(data_dir).join(format!(
            ".serve.lock.stale.{}.{}", std::process::id(),
            hex_bytes(&urandom_bytes(8))));
        match std::fs::rename(&lock_dir, &stale_path) {
            Ok(()) => {
                let moved = read_lock_owner_json(&stale_path);
                let same = match (&observed, &moved) {
                    (Some(a), Some(b)) => a.3 == b.3 && a.0 == b.0,
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    // Yang terpindah bukan lock stale yang diamati:
                    // kembalikan sebisa mungkin, jangan lanjut.
                    for _ in 0..25 {
                        if !lock_dir.exists()
                            && std::fs::rename(&stale_path, &lock_dir).is_ok() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    return Err("serve lock berganti pemilik saat direbut; \
                                coba lagi sebentar".into());
                }
                if std::fs::symlink_metadata(&stale_path)
                    .map(|m| m.is_dir()).unwrap_or(false) {
                    let _ = std::fs::remove_dir_all(&stale_path);
                } else {
                    let _ = std::fs::remove_file(&stale_path);
                }
                let _ = fsync_dir(std::path::Path::new(data_dir));
                // coba mkdir lagi
            }
            Err(_) => continue, // perebut lain menang; nilai ulang
        }
    }
    Err("serve lock tidak bisa diperoleh (persaingan berulang); coba lagi".into())
}
/// Cek lengkap sebelum serve: operation lock, pidfile/listener, klaim
/// .serve.lock, lalu cek ulang pidfile/listener/operation lock sesudah
/// klaim (menutup race dua serve bersamaan). Klaim dipegang pemanggil
/// selama server hidup.
fn ensure_no_running_server_for_serve(data_dir: &str, port: u16)
    -> Result<ServeClaim, String> {
    check_operation_lock_for_serve(data_dir)?;
    check_pidfile_and_listener_for_serve(data_dir, port)?;
    // Cek pidfile/socket versi cli juga (target_state terverifikasi).
    cli::ensure_no_running_server_for_serve()?;
    let claim = acquire_serve_claim(data_dir)?;
    // Sesudah klaim: bila cek ulang gagal, claim ter-drop dan lock lepas.
    check_operation_lock_for_serve(data_dir)?;
    check_pidfile_and_listener_for_serve(data_dir, port)?;
    Ok(claim)
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // help/version tidak menyentuh env: env rusak tidak boleh menolak
    // bantuan/cek versi. Perintah lain: validasi env
    // (PORT/DATA_DIR/ROUTER_API_KEY) sebelum dispatch/server,
    // konfigurasi invalid berhenti exit 2, tidak jalan setengah.
    let env_free = args.len() == 1
        && matches!(args[0].as_str(), "help" | "--help" | "-h"
                    | "version" | "--version" | "-V");
    if !env_free {
        if let Err(e) = cli::validate_env() {
            eprintln!("GAGAL: {}", strip_control(&e));
            std::process::exit(2);
        }
    }
    if let Some(code) = cli::dispatch(&args).await {
        std::process::exit(code);
    }
    // ROUTER_API_KEY lemah ditolak di main juga (minimum 16), sebelum
    // serve claim/DB, walau validasi cli belum menaikkannya.
    if let Ok(k) = std::env::var("ROUTER_API_KEY") {
        if !local_key_valid(&k) {
            eprintln!("GAGAL: ROUTER_API_KEY terlalu lemah/tidak valid: minimal \
                       {} byte, maksimal 512, tanpa karakter control dan tanpa \
                       spasi di tepi", LOCAL_KEY_MIN_LEN);
            std::process::exit(2);
        }
    }
    let data_dir_raw = cli::data_dir();
    let allow_shared = std::env::var("ALLOW_SHARED_DATA_DIR").ok().as_deref() == Some("1");
    // Cek shared storage sesudah canonicalize/symlink: DATA_DIR symlink
    // atau ../ menuju /sdcard tetap tertangkap. Cek pertama sebelum
    // membuat folder (canonicalize_lenient), cek ulang sesudah folder
    // ada dengan canonicalize penuh.
    let lenient = canonicalize_lenient(std::path::Path::new(&data_dir_raw));
    if is_shared_storage_path(&lenient) && !allow_shared {
        eprintln!("DATA_DIR {} (canonical {}) berada di storage bersama Android. \
                   Database berisi API key, pindahkan ke folder privat Termux, \
                   atau set ALLOW_SHARED_DATA_DIR=1 bila sadar risikonya.",
            strip_control(&data_dir_raw), strip_control(&lenient.to_string_lossy()));
        std::process::exit(2);
    }
    if let Err(e) = std::fs::create_dir_all(&data_dir_raw) {
        eprintln!("GAGAL: membuat DATA_DIR {}: {}",
            strip_control(&data_dir_raw), strip_control(&e.to_string()));
        std::process::exit(2);
    }
    let data_dir = match std::fs::canonicalize(&data_dir_raw) {
        Ok(c) => c.to_string_lossy().into_owned(),
        Err(e) => {
            eprintln!("GAGAL: canonicalize DATA_DIR {}: {}",
                strip_control(&data_dir_raw), strip_control(&e.to_string()));
            std::process::exit(2);
        }
    };
    if is_shared_storage_path(std::path::Path::new(&data_dir)) && !allow_shared {
        eprintln!("DATA_DIR {} berada di storage bersama Android. Database berisi \
                   API key, pindahkan ke folder privat Termux, atau set \
                   ALLOW_SHARED_DATA_DIR=1 bila sadar risikonya.",
            strip_control(&data_dir));
        std::process::exit(2);
    }
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      if let Err(e) = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700)) {
          eprintln!("PERINGATAN KERAS: permission DATA_DIR gagal diatur 0700: {}",
              strip_control(&e.to_string()));
      } }
    let port: u16 = cli::port();
    // Satu instance per DATA_DIR: cek pidfile/listener/operation lock
    // dan klaim .serve.lock SEBELUM DB/bind/tulis pidfile. Instance
    // lain jalan, pendengar asing, atau update/install berjalan =
    // exit jelas, pidfile/port instance lain tidak disentuh.
    let _serve_claim = match ensure_no_running_server_for_serve(&data_dir, port) {
        Ok(claim) => claim,
        Err(e) => {
            eprintln!("GAGAL: {}", strip_control(&e));
            std::process::exit(1);
        }
    };
    let db_path = format!("{}/data.sqlite", data_dir);
    let conn = init_db(&db_path);
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      for suffix in ["", "-wal", "-shm"] {
          let path = format!("{}{}", db_path, suffix);
          if std::path::Path::new(&path).exists() {
              if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
                  eprintln!("PERINGATAN KERAS: permission {} gagal diatur 0600: {}", path, e);
              }
          }
      } }
    // Key env lemah ditolak; key DB lemah/control dirotasi dan disimpan.
    let env_key = std::env::var("ROUTER_API_KEY").ok();
    let local_key = match resolve_local_key(&conn, env_key.as_deref(),
        std::env::var("ROTATE_LOCAL_KEY").ok().as_deref() == Some("1")) {
        Ok(k) => k,
        Err(e) => {
            eprintln!("GAGAL: {}", strip_control(&e));
            std::process::exit(2);
        }
    };
    let state = make_state(conn, http_client(), local_key.clone());
    // Database lama terenkripsi + env MASTER_PASSWORD benar: dekripsi
    // permanen sekali saat start (backup dibuat dulu di migrate_decrypt).
    // Salah: database tetap terkunci, dashboard minta password sekali.
    if let Ok(pw) = std::env::var("MASTER_PASSWORD") {
        if encryption_locked(&state) {
            match migrate_decrypt(&state, &pw) {
                Ok(v) => eprintln!("[migrasi] database lama didekripsi permanen lewat env MASTER_PASSWORD ({} nilai, backup {})",
                    v["decrypted"].as_u64().unwrap_or(0),
                    v["backup"].as_str().unwrap_or("-")),
                Err((_, e)) => eprintln!("[migrasi] env MASTER_PASSWORD ditolak: {}", strip_control(&e)),
            }
        }
    }
    // Backup otomatis: cek saat start, lalu berkala tiap 6 jam; file dibuat
    // hanya bila backup terakhir lebih dari 24 jam, rotasi simpan 7.
    { let st = state.clone();
      tokio::spawn(async move {
          loop {
              maybe_auto_backup(&st);
              tokio::time::sleep(std::time::Duration::from_secs(6 * 3600)).await;
          }
      }); }
    let app = build_router(state);
    let addr = format!("127.0.0.1:{}", port);
    let listener = {
        let mut last_err = None;
        let mut bound = None;
        for _ in 0..50 {
            match tokio::net::TcpListener::bind(&addr).await {
                Ok(l) => { bound = Some(l); break; }
                Err(e) => { last_err = Some(e);
                    if std::env::var("UPDATE_RESTART").ok().as_deref() != Some("1") { break; }
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await; }
            }
        }
        match bound {
            Some(l) => l,
            None => {
                eprintln!("GAGAL: bind {}: {}",
                    strip_control(&addr),
                    strip_control(&format!("{:?}", last_err)));
                std::process::exit(1);
            }
        }
    };
    cli::write_pidfile();
    eprint!("{}", startup_banner(&addr, &local_key, &db_path, term_color(), stderr_is_tty()));
    // ConnectInfo untuk rate limit challenge /healthz per IP peer.
    axum::serve(listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            #[cfg(unix)]
            {
                let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("signal handler");
                tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
            }
            #[cfg(not(unix))]
            { let _ = ctrl_c.await; }
            cli::remove_pidfile_if_own();
            println!("Menerima sinyal berhenti, shutdown rapi.");
        })
        .await.expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixture ELF64 LE utuh arch host ukuran binary asli (>=1 MiB,
    /// satu PT_LOAD mencakup seluruh file): lolos
    /// validate_executable_elf_*, tapi tidak bisa dieksekusi
    /// (entry 0 / mode file biasa) sehingga probe version gagal
    /// seperti binary legacy.
    fn elf_fixture(marker: &[u8]) -> Vec<u8> {
        let size = 1024 * 1024usize;
        let mut v = vec![0u8; size];
        v[..4].copy_from_slice(b"\x7fELF");
        v[4] = 2; v[5] = 1; v[6] = 1;
        v[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        let machine: u16 = if std::env::consts::ARCH == "aarch64" {
            183
        } else if std::env::consts::ARCH == "riscv64" { 243 } else { 62 };
        v[18..20].copy_from_slice(&machine.to_le_bytes());
        v[20..24].copy_from_slice(&1u32.to_le_bytes());
        v[24..32].copy_from_slice(&256u64.to_le_bytes()); // e_entry
        v[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        v[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        v[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        v[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        v[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
        // PT_LOAD R+X offset 0, filesz=memsz=seluruh file,
        // entry 256 di dalamnya.
        v[64..68].copy_from_slice(&1u32.to_le_bytes());
        v[64 + 4..64 + 8].copy_from_slice(&5u32.to_le_bytes());
        v[64 + 32..64 + 40].copy_from_slice(&(size as u64).to_le_bytes());
        v[64 + 40..64 + 48].copy_from_slice(&(size as u64).to_le_bytes());
        v[256..256 + marker.len()].copy_from_slice(marker);
        v
    }
    #[test]
    fn banner_struktur_dan_api_key_utuh() {
        let b = startup_banner("127.0.0.1:20128", "sk-lokal-contoh-utuh", "/data/data/com.termux/files/home/.nekorouter/data.sqlite", false, true);
        assert!(!b.contains("NekoRouter v"), "tidak ada baris NekoRouter vX: {}", b);
        let ver_line = b.lines().nth(4).unwrap_or("");
        assert_eq!(ver_line.trim(), format!("v{}", VERSION), "versi di bawah banner: {:?}", b);
        assert!(ver_line.starts_with(' '), "versi rata kanan: {:?}", ver_line);
        let art_width = b.lines().take(4).map(|l| l.chars().count()).max().unwrap_or(0);
        assert_eq!(ver_line.chars().count(), art_width, "versi sejajar lebar banner");
        assert!(b.contains("Base URL  : http://127.0.0.1:20128/v1"), "{}", b);
        assert!(b.contains("Dashboard : http://127.0.0.1:20128/dashboard"), "{}", b);
        // API key lokal tampil utuh atas perintah Jack, tidak disamarkan.
        assert!(b.contains("API key   : sk-lokal-contoh-utuh"), "{}", b);
        assert!(b.contains("Data      : /data/data/com.termux/files/home/.nekorouter/data.sqlite"), "{}", b);
        assert!(b.trim_end().ends_with("Log:"), "banner harus ditutup Log:: {}", b);
        // Non-TTY / NO_COLOR: tidak ada kode ANSI sama sekali.
        assert!(!b.contains('\x1b'), "banner polos mengandung ANSI");
    }
    #[test]
    fn banner_non_tty_key_tersamar_dan_log_strip_escape() {
        let b = startup_banner("127.0.0.1:20128", "sk-lokal-contoh-utuh", "/tmp/data.sqlite", false, false);
        assert!(!b.contains("sk-lokal-contoh-utuh"), "key utuh bocor ke log file: {}", b);
        let evil = colorize_log("[chat] model=x\x1b[31mPALSU status=200", true);
        assert_eq!(evil.matches("\x1b[").count(), 6, "escape suntikan harus dibuang: {:?}", evil);
        assert!(!strip_control("a\x1b[31mb\n").contains('\x1b'));
    }
    #[test]
    fn banner_tty_berwarna() {
        let b = startup_banner("127.0.0.1:20128", "sk-lokal-contoh", "/tmp/data.sqlite", true, true);
        assert!(b.contains("\x1b[1;38;5;208m"), "judul harus amber: {:?}", b);
        assert!(b.contains("sk-lokal-contoh"), "API key utuh juga di mode warna");
    }
    #[test]
    fn health_challenge_proof_dan_validasi() {
        // Vektor tetap dihitung independen (HMAC-SHA256) dari format pesan
        // terkunci, bukan dari fungsi yang dites.
        let challenge = "a".repeat(64);
        let proof = health_proof("sk-local-testkey", &challenge, 1234, "0.9.0",
            20128, "/data/data/com.termux/files/home/.nekorouter", 987654);
        assert_eq!(proof,
            "0044cadf06601e1e1a4d6104858921d17ac37e4c6747bdbe1d8f25b2ae79c6c2");
        assert!(valid_challenge(&challenge));
        assert!(valid_challenge(&"0123456789abcdef".repeat(4)));
        assert!(!valid_challenge(""));
        assert!(!valid_challenge(&"a".repeat(63)));
        assert!(!valid_challenge(&"a".repeat(65)));
        assert!(!valid_challenge(&format!("{}g", "a".repeat(63))));
        assert!(!valid_challenge(&format!("{} ", "a".repeat(63))));
        // Ekstraksi query: tanpa challenge, satu, ganda, persen-encoding.
        assert_eq!(extract_challenge(None), Ok(None));
        assert_eq!(extract_challenge(Some("x=1")), Ok(None));
        assert_eq!(extract_challenge(Some(&format!("challenge={}", challenge))),
            Ok(Some(challenge.clone())));
        assert_eq!(extract_challenge(Some(&format!(
            "challenge={0}&challenge={0}", challenge))), Err(()));
        assert_eq!(extract_challenge(Some("challenge=")), Ok(Some(String::new())));
    }
    #[tokio::test]
    async fn healthz_endpoint_challenge_invalid_400_dan_proof_cocok() {
        let db = tmp_db("healthz-challenge");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        // Tanpa challenge: bentuk lama persis.
        let v: Value = c.get(format!("{}/healthz", base)).send().await.unwrap()
            .json().await.unwrap();
        assert_eq!(v, json!({"ok":true,"version":VERSION}));
        // Challenge invalid: 400.
        for bad in ["", "abc", &"a".repeat(63), &format!("{}z", "a".repeat(63))] {
            let r = c.get(format!("{}/healthz?challenge={}", base, bad))
                .send().await.unwrap();
            assert_eq!(r.status(), 400, "challenge {:?} harus 400", bad);
        }
        // Challenge valid: identitas lengkap dan proof bisa diverifikasi
        // dengan key lokal test_state.
        let challenge = "b".repeat(64);
        let v: Value = c.get(format!("{}/healthz?challenge={}", base, challenge))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["version"], VERSION);
        assert_eq!(v["pid"].as_u64(), Some(std::process::id() as u64));
        assert!(v["port"].as_u64().is_some());
        assert!(v["data_dir"].as_str().is_some());
        assert!(v["start_time"].as_str().unwrap_or("0").parse::<u64>().unwrap_or(0) > 0);
        let expected = health_proof("sk-test-local", &challenge,
            v["pid"].as_u64().unwrap() as u32, VERSION,
            v["port"].as_u64().unwrap() as u16,
            v["data_dir"].as_str().unwrap(),
            v["start_time"].as_str().unwrap().parse().unwrap());
        assert_eq!(v["proof"].as_str(), Some(expected.as_str()));
    }
    #[test]
    fn update_check_downgrade_tidak_ditawarkan() {
        assert_eq!(update_available_for("0.9.0", "0.9.1"), Some(true));
        assert_eq!(update_available_for("0.9.0", "0.10.0"), Some(true));
        assert_eq!(update_available_for("0.9.0", "0.9.0"), Some(false));
        assert_eq!(update_available_for("0.9.0", "0.8.9"), Some(false));
        assert_eq!(update_available_for("0.9.0", "v0.8.0"), Some(false));
        assert_eq!(update_available_for("0.9.0", "bukan-versi"), None);
        assert_eq!(update_available_for("0.9.0", ""), None);
        // Semver harus persis: dua segmen/leading zero/build metadata
        // bukan target valid; prerelease tidak pernah ditawarkan.
        assert_eq!(update_available_for("0.9.0", "0.10"), None);
        assert_eq!(update_available_for("0.9.0", "01.0.0"), None);
        assert_eq!(update_available_for("0.9.0", "0.10.0+build"), None);
        assert_eq!(update_available_for("0.9.0", "0.10.0-beta.1"), Some(false));
        assert_eq!(update_available_for("0.9.0", "1.0.0-rc1"), Some(false));
        assert!(is_prerelease_semver("0.10.0-beta.1"));
        assert!(!is_prerelease_semver("0.10.0"));
        assert!(!is_prerelease_semver("0.10-beta"));
        // Hash VERSION di SHA256SUMS: nama persis, bukan substring binary.
        let version_hash = hex_bytes(&sha256(b"0.9.1\n"));
        let sums = format!("{}  nekorouter-arm64\n{}  VERSION\n",
            "0".repeat(64), version_hash);
        assert_eq!(expected_hash_for(&sums, "VERSION"),
            Ok(Some(version_hash.clone())));
        assert_eq!(expected_hash_for(&sums, "nekorouter-arm64"),
            Ok(Some("0".repeat(64))));
        assert!(expected_hash_for("abc  VERSION\n", "VERSION").is_err());
        assert_eq!(expected_hash_for("", "VERSION"), Ok(None));
        // Duplikat identik boleh, duplikat konflik ditolak (file apa pun).
        let dup_same = format!("{0}  VERSION\n{0}  VERSION\n", version_hash);
        assert_eq!(expected_hash_for(&dup_same, "VERSION"),
            Ok(Some(version_hash.clone())));
        let dup_conflict = format!("{}  VERSION\n{}  VERSION\n",
            version_hash, "f".repeat(64));
        assert!(expected_hash_for(&dup_conflict, "VERSION").is_err());
        let dup_other = format!("{}  VERSION\n{}  nekorouter-arm64\n{}  nekorouter-arm64\n",
            version_hash, "0".repeat(64), "1".repeat(64));
        assert!(expected_hash_for(&dup_other, "VERSION").is_err());
    }
    #[test]
    fn already_latest_butuh_hash_dan_versi_proses() {
        assert!(is_already_latest("aa", "aa", "0.9.0", "0.9.0"));
        // Disk sudah baru tapi proses lama: bukan already_latest, restart.
        assert!(!is_already_latest("aa", "aa", "0.9.1", "0.9.0"));
        assert!(!is_already_latest("bb", "aa", "0.9.0", "0.9.0"));
    }
    #[test]
    fn supervisor_args_semua_nilai_hex() {
        let args = supervisor_args(4321, 987654, "/data/my dir/nekorouter=x",
            "/data/my dir/nekorouter=x.bak", "0.9.1", "/data/my dir/.nekorouter",
            20128, "token-abc", "update", "0.9.0");
        assert_eq!(args[0], "__supervise-update");
        let keys: Vec<&str> = args[1..].iter()
            .map(|a| a.split_once('=').unwrap().0).collect();
        assert_eq!(keys, ["old_pid", "old_start", "exe", "bak",
            "expected_version", "data_dir", "port", "lock_token", "mode",
            "old_version"]);
        let decode = |a: &str| -> String {
            let hex = a.split_once('=').unwrap().1;
            let bytes: Vec<u8> = (0..hex.len()).step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
            String::from_utf8(bytes).unwrap()
        };
        let values: Vec<String> = args[1..].iter().map(|a| decode(a)).collect();
        assert_eq!(values, ["4321", "987654", "/data/my dir/nekorouter=x",
            "/data/my dir/nekorouter=x.bak", "0.9.1", "/data/my dir/.nekorouter",
            "20128", "token-abc", "update", "0.9.0"]);
    }
    #[test]
    fn banner_strip_control_key_dan_db_path() {
        let b = startup_banner("127.0.0.1:20128",
            "sk-aman\x1b[31mPALSU\nbaris", "/tmp/\x1b]8;;http://jahat\x07data.sqlite",
            false, true);
        assert!(!b.contains('\x1b'), "escape dari key/db_path bocor: {:?}", b);
        assert!(b.contains("sk-aman[31mPALSUbaris"), "{}", b);
    }
    #[test]
    fn redact_secrets_format_umum() {
        let cases = [
            ("Authorization: Bearer abcdefghijklmnop", "abcdefghijklmnop"),
            ("authorization: Basic dXNlcjpwYXNzd29yZA==", "dXNlcjpwYXNzd29yZA"),
            ("x-api-key: rahasia-key-123456", "rahasia-key-123456"),
            ("{\"api_key\": \"json-secret-123456\"}", "json-secret-123456"),
            ("access_token=tok-rahasia-123&x=1", "tok-rahasia-123"),
            ("client_secret: cs-rahasia-123456", "cs-rahasia-123456"),
            ("password=hunter2rahasia", "hunter2rahasia"),
            ("Cookie: session=abc123rahasia; theme=dark", "abc123rahasia"),
            ("https://user:p4ssw0rdrahasia@example.com/v1", "p4ssw0rdrahasia"),
            ("key gsk_1234567890abcdef", "1234567890abcdef"),
            ("key AIzaSy1234567890abcdef", "Sy1234567890abcdef"),
            ("token ghp_1234567890abcdef", "1234567890abcdef"),
            ("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart", "hbGciOiJIUzI1NiJ9"),
            ("?key=1234567890abcdefghij&x=1", "1234567890abcdefghij"),
        ];
        for (input, secret) in cases {
            let out = redact_secrets(input);
            assert!(!out.contains(secret), "{:?} -> {:?} masih bocor", input, out);
            assert!(out.contains("••••"), "{:?} -> {:?}", input, out);
        }
        // Bukan secret: hitungan token dan label provider pendek utuh.
        assert_eq!(redact_secrets("[chat] key=openrouter model=x tokens=239/130 status=200"),
            "[chat] key=openrouter model=x tokens=239/130 status=200");
        let pem = redact_secrets("-----BEGIN PRIVATE KEY-----\nMIIBsecret\n-----END PRIVATE KEY-----");
        assert!(!pem.contains("MIIBsecret"), "{}", pem);
    }
    #[test]
    fn local_key_lemah_env_ditolak_db_dirotasi() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT);").unwrap();
        // Env lemah/control: Err, tidak jatuh ke DB.
        assert!(resolve_local_key(&conn, Some("pendek"), false).is_err());
        assert!(resolve_local_key(&conn, Some("123456789012345"), false).is_err());
        assert!(resolve_local_key(&conn, Some("12345678901234\x1b[31m56"), false).is_err());
        assert_eq!(resolve_local_key(&conn, Some("1234567890123456"), false).unwrap(),
            "1234567890123456");
        // DB kosong: dibuat dan tersimpan.
        let k1 = resolve_local_key(&conn, None, false).unwrap();
        assert!(local_key_valid(&k1));
        assert_eq!(kv_get(&conn, "local_api_key").as_deref(), Some(k1.as_str()));
        // DB lemah: dirotasi, tersimpan, beda dari lama.
        kv_set(&conn, "local_api_key", "lemah");
        let k2 = resolve_local_key(&conn, None, false).unwrap();
        assert!(local_key_valid(&k2) && k2 != "lemah");
        assert_eq!(kv_get(&conn, "local_api_key").as_deref(), Some(k2.as_str()));
        // DB control: dirotasi juga.
        kv_set(&conn, "local_api_key", "panjang-tapi\x1b[31mcontrol");
        let k3 = resolve_local_key(&conn, None, false).unwrap();
        assert!(local_key_valid(&k3));
        assert_eq!(kv_get(&conn, "local_api_key").as_deref(), Some(k3.as_str()));
        // DB valid dipertahankan.
        assert_eq!(resolve_local_key(&conn, None, false).unwrap(), k3);
    }
    #[test]
    fn health_challenge_rate_bucket() {
        let mut map = HashMap::new();
        for _ in 0..120 {
            assert!(health_challenge_allow(&mut map, "127.0.0.1", 1000));
        }
        assert!(!health_challenge_allow(&mut map, "127.0.0.1", 1000));
        // IP lain bucket sendiri; refill 5/detik: sesudah 2 detik
        // tepat 10 token lagi.
        assert!(health_challenge_allow(&mut map, "127.0.0.2", 1000));
        for _ in 0..10 {
            assert!(health_challenge_allow(&mut map, "127.0.0.1", 1002));
        }
        assert!(!health_challenge_allow(&mut map, "127.0.0.1", 1002));
    }
    #[tokio::test]
    async fn healthz_challenge_rate_limit_429() {
        let db = tmp_db("healthz-rate");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let challenge = "c".repeat(64);
        // Burst 120 + refill 5/detik: loop sampai 429 muncul
        // (konsumsi jauh lebih cepat dari refill).
        let mut limited = false;
        for _ in 0..400 {
            let status = c.get(format!("{}/healthz?challenge={}", base, challenge))
                .send().await.unwrap().status().as_u16();
            if status == 429 { limited = true; break; }
            assert_eq!(status, 200);
        }
        assert!(limited, "challenge tidak pernah kena rate limit 429");
        // Tanpa challenge tetap jalan.
        let r = c.get(format!("{}/healthz", base)).send().await.unwrap();
        assert_eq!(r.status(), 200);
    }
    #[test]
    fn shared_storage_dan_canonicalize_lenient() {
        use std::path::Path;
        assert!(is_shared_storage_path(Path::new("/sdcard")));
        assert!(is_shared_storage_path(Path::new("/sdcard/Download/x")));
        assert!(is_shared_storage_path(Path::new("/storage/emulated/0/x")));
        assert!(!is_shared_storage_path(Path::new("/sdcard2/x")));
        assert!(!is_shared_storage_path(Path::new("/data/data/com.termux/files/home")));
        // Symlink menuju folder lain terselesaikan walau sisa path belum ada.
        let dir = std::env::temp_dir().join(format!(
            "9rt-canon-{}-{}", std::process::id(), hex_bytes(&urandom_bytes(4))));
        let real = dir.join("real");
        std::fs::create_dir_all(&real).unwrap();
        #[cfg(unix)]
        {
            let link = dir.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let resolved = canonicalize_lenient(&link.join("belum-ada"));
            assert_eq!(resolved, std::fs::canonicalize(&real).unwrap().join("belum-ada"));
            let resolved2 = canonicalize_lenient(&link.join("../real"));
            assert_eq!(resolved2, std::fs::canonicalize(&real).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn metadata_backup_anti_symlink_ukuran_dan_basi() {
        let dir = std::env::temp_dir().join(format!(
            "9rt-meta-{}-{}", std::process::id(), hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        assert!(read_backup_metadata(&dir_s).unwrap().is_none());
        let hash = "a".repeat(64);
        write_backup_metadata(&dir_s, "0.9.0", &hash,
            &dir.join("exe"), &dir.join("exe.bak")).unwrap();
        let (v, _) = read_backup_metadata(&dir_s).unwrap().unwrap();
        assert_eq!(backup_metadata_version(&v, &hash).as_deref(), Some("0.9.0"));
        // Hash beda = metadata basi, versi tidak dipercaya.
        assert_eq!(backup_metadata_version(&v, &"b".repeat(64)), None);
        // Terlalu besar ditolak.
        std::fs::write(backup_metadata_path(&dir_s), vec![b'x'; 70 * 1024]).unwrap();
        assert!(read_backup_metadata(&dir_s).is_err());
        // Symlink ditolak walau target JSON valid.
        #[cfg(unix)]
        {
            let target = dir.join("target.json");
            std::fs::write(&target, "{\"version\":\"0.9.0\"}").unwrap();
            let _ = std::fs::remove_file(backup_metadata_path(&dir_s));
            std::os::unix::fs::symlink(&target, backup_metadata_path(&dir_s)).unwrap();
            assert!(read_backup_metadata(&dir_s).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn elf_trio_wajib_elf64_le_aarch64() {
        let mk = |class: u8, data: u8, machine: u16| {
            let mut bytes = vec![0u8; 1024 * 1024 + 64];
            bytes[..4].copy_from_slice(b"\x7fELF");
            bytes[4] = class;
            bytes[5] = data;
            bytes[6] = 1;
            bytes[16..18].copy_from_slice(&3u16.to_le_bytes());
            bytes[18..20].copy_from_slice(&machine.to_le_bytes());
            bytes[20..24].copy_from_slice(&1u32.to_le_bytes());
            bytes[24..32].copy_from_slice(&256u64.to_le_bytes());
            bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
            bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
            bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
            bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
            bytes[58..60].copy_from_slice(&64u16.to_le_bytes());
            bytes[64..68].copy_from_slice(&1u32.to_le_bytes());
            bytes[68..72].copy_from_slice(&5u32.to_le_bytes());
            bytes[64 + 32..64 + 40]
                .copy_from_slice(&((1024 * 1024 + 64) as u64).to_le_bytes());
            bytes[64 + 40..64 + 48]
                .copy_from_slice(&((1024 * 1024 + 64) as u64).to_le_bytes());
            cli::Downloaded { sha256: hex_bytes(&sha256(&bytes)),
                version: VERSION.to_string(), bytes }
        };
        assert!(validate_downloaded(&mk(2, 1, 183)).is_ok());
        // Magic saja / arsitektur lain / 32-bit / big-endian ditolak
        // walau hash trio cocok.
        assert!(validate_downloaded(&mk(2, 1, 62)).is_err()); // x86_64
        assert!(validate_downloaded(&mk(1, 1, 183)).is_err()); // ELF32
        assert!(validate_downloaded(&mk(2, 2, 183)).is_err()); // BE
        assert!(validate_downloaded(&mk(0, 0, 0)).is_err()); // magic saja
    }
    #[test]
    fn rollback_version_bak_legacy_tanpa_metadata_tanpa_probe() {
        let dir = std::env::temp_dir().join(format!(
            "9rt-verbak-{}-{}", std::process::id(), hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = dir.join("nekorouter.bak");
        // Bak ELF utuh arch host tapi tidak menjawab version
        // (fixture entry 0, mode biasa): probe pasti gagal, jadi Ok
        // membuktikan klaim legacy ditoleransi sesudah validasi ELF.
        let bak_bytes = elf_fixture(b"binary-legacy-0.6.0");
        std::fs::write(&bak, &bak_bytes).unwrap();
        let bak_hash = hex_bytes(&sha256(&bak_bytes));
        let data_s = dir.to_string_lossy().into_owned();
        // Tanpa metadata + VERSION.bak legacy (kasus install 0.6->0.9).
        std::fs::write(dir.join("VERSION.bak"), "0.6.0\n").unwrap();
        assert_eq!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s)
            .unwrap(), "0.6.0");
        // Metadata basi (hash tidak cocok) tetap jatuh ke VERSION.bak.
        write_backup_metadata(&data_s, "0.9.0", &"a".repeat(64),
            &exe, &bak).unwrap();
        assert_eq!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s)
            .unwrap(), "0.6.0");
        // Metadata hash-cocok >=0.9 tetap wajib probe: bak bukan
        // binary valid, jadi metadata tidak dipercaya membabi buta.
        write_backup_metadata(&data_s, "0.9.1", &bak_hash, &exe, &bak).unwrap();
        assert!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s).is_err(),
            "metadata >=0.9 tanpa probe lolos");
        // Metadata legacy hash-cocok tidak di-probe (binary legacy
        // menafsirkan version sebagai serve).
        write_backup_metadata(&data_s, "0.6.0", &bak_hash, &exe, &bak).unwrap();
        assert_eq!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s)
            .unwrap(), "0.6.0");
        // Keduanya tidak ada/rusak: probe aman gagal = Err jelas.
        let _ = std::fs::remove_file(backup_metadata_path(&data_s));
        std::fs::write(dir.join("VERSION.bak"), "bukan-versi\n").unwrap();
        assert!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s).is_err());
        let _ = std::fs::remove_file(dir.join("VERSION.bak"));
        assert!(resolve_bak_version(&exe, &bak, &bak_hash, &data_s).is_err());
        // Supervisor: bak legacy dari image berjalan, >=0.9 dari bak.
        assert_eq!(supervisor_binary(&bak, "0.9.0").unwrap(), bak);
        if std::path::Path::new("/proc/self/exe").exists() {
            assert_eq!(supervisor_binary(&bak, "0.6.0").unwrap(),
                std::path::PathBuf::from("/proc/self/exe"));
        }
        assert!(is_legacy_version("0.6.0") && is_legacy_version("0.8.9"));
        assert!(!is_legacy_version("0.9.0") && !is_legacy_version("v0.6.0"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn probe_legacy_serve_isolasi_temp() {
        // Fake legacy: argumen apa pun = serve (init di DATA_DIR,
        // banner, keluar). Probe wajib memberinya DATA_DIR/HOME temp
        // + port bebas + env bersih, dan gagal bersih (bukan versi).
        let dir = std::env::temp_dir().join(format!(
            "9rt-probe-test-{}-{}", std::process::id(),
            hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker.txt");
        let src = dir.join("fake.rs");
        std::fs::write(&src, format!(r#"
fn main() {{
    let data = std::env::var("DATA_DIR").unwrap_or_default();
    let port = std::env::var("PORT").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let secret = std::env::var("PROBE_SECRET_TEST").unwrap_or_default();
    std::fs::write({marker:?},
        format!("{{}}\n{{}}\n{{}}\n{{}}\n", data, port, home, secret)).unwrap();
    println!("NekoRouter jalan di port {{}}", port);
}}
"#, marker = marker.to_string_lossy())).unwrap();
        let exe = dir.join("fake-legacy");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let compiled = std::process::Command::new(&rustc)
            .args(["-O", "-o"]).arg(&exe).arg(&src)
            .status().expect("jalankan rustc untuk fake legacy probe");
        assert!(compiled.success());
        // Pad >1MiB supaya lolos read_regular_binary seperti binary
        // asli, tanpa memotong binary yang sudah lebih besar (ELF
        // terpotong memang wajib ditolak validasi rollback).
        let mut bytes = std::fs::read(&exe).unwrap();
        if bytes.len() < 1024 * 1024 + 64 {
            bytes.resize(1024 * 1024 + 64, 0);
        }
        std::fs::write(&exe, &bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe,
                std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("PROBE_SECRET_TEST", "jangan-bocor");
        let result = probe_binary_version(&exe);
        std::env::remove_var("PROBE_SECRET_TEST");
        assert!(result.is_err(), "banner serve bukan versi: {:?}", result);
        let seen = std::fs::read_to_string(&marker).unwrap();
        let lines: Vec<&str> = seen.lines().collect();
        assert!(lines[0].contains("9rt-probe-")
            && lines[0].ends_with("/data"), "DATA_DIR bukan temp: {}", seen);
        assert!(lines[1].parse::<u16>().map(|p| p > 0).unwrap_or(false),
            "PORT bukan port bebas valid: {}", seen);
        assert!(lines[2].contains("9rt-probe-")
            && lines[2].ends_with("/home"), "HOME bukan temp: {}", seen);
        assert_eq!(lines[3], "", "env tidak dibersihkan: {}", seen);
        // Folder temp probe dibersihkan sesudahnya.
        let temp_root = std::path::Path::new(lines[0]).parent().unwrap();
        assert!(!temp_root.exists(), "temp probe tertinggal");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn ssrf_ip_privat_dan_pin_pilih_ipv4() {
        for ip in ["127.0.0.1", "10.0.0.1", "192.168.1.1", "172.16.0.1",
                   "169.254.1.1", "100.64.0.1", "0.0.0.0", "198.18.0.1",
                   "192.0.2.1", "224.0.0.1", "255.255.255.255",
                   "::1", "::", "fd00::1", "fe80::1", "2001:db8::1",
                   "::ffff:127.0.0.1", "::ffff:10.0.0.1"] {
            assert!(ip_is_private(ip.parse().unwrap()), "{} harus privat", ip);
            assert!(url_is_private(ip), "{} harus ditolak", ip);
        }
        for ip in ["8.8.8.8", "1.1.1.1", "93.184.216.34",
                   "2606:2800:220:1:248:1893:25c8:1946"] {
            assert!(!ip_is_private(ip.parse().unwrap()), "{} publik", ip);
        }
        assert!(url_is_private("localhost"));
        assert!(url_is_private("foo.local"));
        assert!(!url_is_private("example.com"));
        let addrs: Vec<std::net::SocketAddr> = vec![
            "[2606:2800::1]:443".parse().unwrap(),
            "93.184.216.34:443".parse().unwrap()];
        assert_eq!(choose_pinned_addr(&addrs).unwrap().to_string(),
            "93.184.216.34:443");
        assert_eq!(choose_pinned_addr(&addrs[..1]).unwrap(), addrs[0]);
        assert!(choose_pinned_addr(&[]).is_none());
    }
    #[test]
    fn serve_claim_dan_operation_lock_dan_listener() {
        let dir = std::env::temp_dir().join(format!(
            "9rt-serve-{}-{}", std::process::id(), hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        // Klaim pertama ok, kedua ditolak selagi pemilik hidup, sesudah
        // drop bisa klaim lagi.
        let claim = acquire_serve_claim(&dir_s).unwrap();
        assert!(acquire_serve_claim(&dir_s).is_err());
        drop(claim);
        let claim2 = acquire_serve_claim(&dir_s).unwrap();
        drop(claim2);
        // Operation lock aktif milik proses ini (bukan ancestor) ditolak.
        let lock_dir = dir.join(".operation.lock");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let owner = json!({"pid": std::process::id(),
            "start_time": proc_self_start_time().to_string(),
            "exe": "/bin/x", "op": "update", "created": now_secs(),
            "token": "a".repeat(32)}).to_string();
        std::fs::write(lock_dir.join("owner.json"), owner).unwrap();
        let err = check_operation_lock_for_serve(&dir_s).unwrap_err();
        assert!(err.contains("update"), "{}", err);
        // Owner mati = stale, boleh lanjut.
        let owner_dead = json!({"pid": 999999,
            "start_time": "1", "exe": "/bin/x", "op": "update",
            "created": now_secs(), "token": "a".repeat(32)}).to_string();
        std::fs::write(lock_dir.join("owner.json"), owner_dead).unwrap();
        assert!(check_operation_lock_for_serve(&dir_s).is_ok());
        // Listener asing di port terpilih ditolak; port bebas ok.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(check_pidfile_and_listener_for_serve(&dir_s, port).is_err());
        drop(listener);
        assert!(check_pidfile_and_listener_for_serve(&dir_s, port).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[tokio::test]
    async fn server_stop_ditolak_409_saat_update_berjalan() {
        let db = tmp_db("stop-conflict");
        let st = test_state(&db);
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer sk-test-local".parse().unwrap());
        UPDATE_RUNNING.store(true, std::sync::atomic::Ordering::SeqCst);
        let resp = api_server_stop(State(st), headers).await;
        UPDATE_RUNNING.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }
    #[test]
    fn proc_stat_start_time_field22() {
        // comm berisi spasi dan kurung; field 22 = 987654.
        let stat = "1234 (nekorouter (x) y) S 1 2 3 4 5 6 7 8 9 10 11 12 \
                    13 14 15 16 17 18 987654 21 22";
        assert_eq!(proc_start_time_from_stat(stat), Some(987654));
        assert_eq!(proc_start_time_from_stat("rusak"), None);
        assert!(proc_self_start_time() > 0);
    }
    #[test]
    fn write_atomic_unique_replace_dan_mode() {
        let dir = std::env::temp_dir().join(format!(
            "9rt-atomic-{}-{}", std::process::id(), hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("nekorouter");
        std::fs::write(&target, b"lama").unwrap();
        write_atomic_unique(&target, b"baru", 0o755).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"baru");
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt;
          assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
              0o755); }
        // Tidak ada tmp tertinggal.
        let leftovers: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "tmp tertinggal: {:?}", leftovers);
        // Rename menimpa symlink itu sendiri, target symlink tidak disentuh.
        #[cfg(unix)]
        {
            let victim = dir.join("victim");
            std::fs::write(&victim, b"aman").unwrap();
            let link = dir.join("link");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            write_atomic_unique(&link, b"pengganti", 0o644).unwrap();
            assert_eq!(std::fs::read(&victim).unwrap(), b"aman");
            assert_eq!(std::fs::read(&link).unwrap(), b"pengganti");
            assert!(!std::fs::symlink_metadata(&link).unwrap()
                .file_type().is_symlink());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn log_berwarna_status_dan_provider() {
        let ok = colorize_log("[chat] provider=openrouter key=openrouter 1 model=z-ai/glm-5.3:free status=200 3132ms tokens=239/130", true);
        assert!(ok.contains("\x1b[1;32m200\x1b[0m"), "status 200 hijau: {:?}", ok);
        assert!(ok.contains("\x1b[36mopenrouter\x1b[0m"), "provider cyan: {:?}", ok);
        assert!(ok.contains("\x1b[35mz-ai/glm-5.3:free\x1b[0m"), "model magenta: {:?}", ok);
        let warn = colorize_log("[chat] provider=openrouter model=x status=429 upstream error", true);
        assert!(warn.contains("\x1b[1;33m429\x1b[0m"), "4xx kuning: {:?}", warn);
        let err = colorize_log("[chat] provider=openrouter model=x gagal koneksi", true);
        assert!(err.contains("\x1b[1;31mgagal\x1b[0m"), "gagal merah: {:?}", err);
        let plain = colorize_log("[chat] provider=openrouter model=x status=500 upstream error", false);
        assert_eq!(plain, "[chat] provider=openrouter model=x status=500 upstream error");
    }
    #[test]
    fn classify_errors() {
        assert_eq!(classify(429), ErrClass::Cooldown);
        assert_eq!(classify(401), ErrClass::Cooldown);
        assert_eq!(classify(500), ErrClass::RetryNext);
        assert_eq!(classify(400), ErrClass::Fatal);
    }
    #[test]
    fn validate_custom_provider() {
        assert!(validate_custom("Ku", "ku", "https://api.x.com/v1").is_ok());
        assert!(validate_custom("", "ku", "https://api.x.com").is_err());
        assert!(validate_custom("Ku", "a/b", "https://api.x.com").is_err());
        assert!(validate_custom("Ku", "ku", "api.x.com").is_err());
    }
    #[test]
    fn models_url_normalization() {
        // OpenAI-compatible: semua bentuk umum user.
        assert_eq!(models_url("https://api.contoh.com", "openai"), "https://api.contoh.com/v1/models");
        assert_eq!(models_url("https://api.contoh.com/v1", "openai"), "https://api.contoh.com/v1/models");
        assert_eq!(models_url("https://api.contoh.com/v1/", "openai"), "https://api.contoh.com/v1/models");
        assert_eq!(models_url("https://example.com/v1/models", "openai"), "https://example.com/v1/models");
        assert_eq!(models_url("https://api.contoh.com/v1/chat/completions", "openai"), "https://api.contoh.com/v1/models");
        assert_eq!(models_url("https://api.contoh.com/api/v1", "openai"), "https://api.contoh.com/api/v1/models");
        // Anthropic.
        assert_eq!(models_url("https://api.anthropic.com", "anthropic"), "https://api.anthropic.com/v1/models");
        assert_eq!(models_url("https://api.anthropic.com/v1", "anthropic"), "https://api.anthropic.com/v1/models");
        assert_eq!(models_url("https://api.anthropic.com/v1/messages", "anthropic"), "https://api.anthropic.com/v1/models");
        // Gemini.
        assert_eq!(models_url("https://generativelanguage.googleapis.com", "gemini"),
            "https://generativelanguage.googleapis.com/v1beta/models");
        assert_eq!(models_url("https://generativelanguage.googleapis.com/v1beta", "gemini"),
            "https://generativelanguage.googleapis.com/v1beta/models");
        assert_eq!(models_url("https://generativelanguage.googleapis.com/v1beta/models", "gemini"),
            "https://generativelanguage.googleapis.com/v1beta/models");
        assert_eq!(models_url("https://api.contoh.com/v1", "gemini"), "https://api.contoh.com/v1beta/models");
        // Parse respons tiap format.
        assert_eq!(parse_model_list(&json!({"data":[{"id":"a"},{"id":"b"}]})), vec!["a", "b"]);
        assert_eq!(parse_model_list(&json!({"models":[{"name":"models/gemini-x"}]})), vec!["gemini-x"]);
        assert_eq!(parse_model_list(&json!([{"id":"c"},"d"])), vec!["c", "d"]);
    }
    #[test]
    fn join_and_cooldown() {
        assert!(cooldown_secs(429, 3) > cooldown_secs(429, 0));
        assert_eq!(encode_segment("a b/c"), "a%20b%2Fc");
    }

    // Regression test bug laporan Jack 2026-12-17.
    async fn spawn(state: Shared) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap() });
        format!("http://{}", addr)
    }
    fn test_state(db_path: &str) -> Shared {
        let conn = init_db(db_path);
        make_state(conn, http_client(), "sk-test-local".into())
    }
    fn tmp_db(tag: &str) -> String {
        let path = std::env::temp_dir().join(format!("9rt-{}-{}.sqlite", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        path.to_string_lossy().into_owned()
    }
    #[tokio::test]
    async fn regression_key_persists_and_model_active() {
        let db = tmp_db("key");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["data"].as_array().unwrap().len(), 0);
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Ku","prefix":"ku","base_url":"https://api.contoh.com/v1",
                "api_key":"sk-dummy-test","format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["data"].as_array().unwrap().iter().any(|m| m["id"] == "ku/m1"));
        let v: Value = c.get(format!("{}/api/models", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["total"].as_u64().unwrap() > 0);
        let r = c.get(format!("{}/model", base)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(r.text().await.unwrap().contains("Model"));
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/custom-providers", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v[0]["has_key"], true);
        assert_eq!(v[0]["accounts"], 1);
        // Endpoint provider bawaan sudah dihapus total.
        let r = c.get(format!("{}/api/providers", base2)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }
    #[tokio::test]
    async fn regression_custom_provider_end_to_end() {
        // Mock upstream OpenAI-compatible.
        let upstream = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"mock-1"},{"id":"mock-2"}]})) }))
            .route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
                Json(json!({"id":"chatcmpl-mock","model":b["model"],
                    "choices":[{"message":{"role":"assistant","content":"halo dari mock"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":4}}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let up = format!("http://{}/v1", up_addr);
        let db = tmp_db("custom");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", "Bearer sk-test-local");
        // Tes koneksi ambil model.
        let v: Value = c.post(format!("{}/api/custom-providers/test", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":up,"api_key":"sk-dummy","format":"openai"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["models"].as_array().unwrap().len(), 2);
        // Tambah custom.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock Saya","prefix":"mockku","base_url":up,"api_key":"sk-dummy",
                "format":"openai","models":["mock-1"],"headers":{},"enabled":true})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let id = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        // Muncul di daftar dan model aktif, chat jalan lewat gateway.
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["data"].as_array().unwrap().iter().any(|m| m["id"] == "mockku/mock-1"));
        let v: Value = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mockku/mock-1","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "halo dari mock");
        // Edit tanpa ganti key, lalu restart, tetap persisten.
        let r = c.put(format!("{}/api/custom-providers/{}", base, id)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock Saya 2","prefix":"mockku","base_url":up,"api_key":"",
                "format":"openai","models":["mock-1","mock-2"],"headers":{},"enabled":true})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/custom-providers", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        assert_eq!(v[0]["has_key"], true);
        assert_eq!(v[0]["models"].as_array().unwrap().len(), 2);
        // Hapus, lalu hapus lagi harus 404 eksplisit.
        let r = c.delete(format!("{}/api/custom-providers/{}", base2, id)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let r = c.delete(format!("{}/api/custom-providers/{}", base2, id)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }
    #[tokio::test]
    async fn regression_fetch_models_and_flat_pool() {
        // Mock upstream Anthropic dan Gemini, cek header auth yang diterima.
        let upstream = Router::new()
            .route("/v1/models", get(|h: HeaderMap| async move {
                if h.get("x-api-key").and_then(|v| v.to_str().ok()) == Some("sk-anth") {
                    Json(json!({"data":[{"id":"claude-mock"}]}))
                } else { Json(json!({"data":[]})) }
            }))
            .route("/v1beta/models", get(|h: HeaderMap| async move {
                if h.get("x-goog-api-key").and_then(|v| v.to_str().ok()) == Some("sk-gem") {
                    Json(json!({"models":[{"name":"models/gemini-mock"}]}))
                } else { Json(json!({"models":[]})) }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("fetch");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Anthropic: base host saja dinormalisasi ke /v1/models.
        let v: Value = c.post(format!("{}/api/custom-providers/fetch-models", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":up,"api_key":"sk-anth","format":"anthropic"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "respons fetch anthropic: {}", v);
        assert_eq!(v["models"][0], "claude-mock");
        // Gemini: base /v1 dinormalisasi ke /v1beta/models.
        let v: Value = c.post(format!("{}/api/custom-providers/fetch-models", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":format!("{}/v1", up),"api_key":"sk-gem","format":"gemini"})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["models"][0], "gemini-mock");
        // Tanpa auth dashboard ditolak (terakhir, rate limit auth gagal).
        let r = c.post(format!("{}/api/custom-providers/fetch-models", base))
            .json(&json!({"base_url":up,"api_key":"sk-anth","format":"anthropic"})).send().await.unwrap();
        assert_eq!(r.status(), 401);
        let r = c.get(format!("{}/api/providers", base)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 404);
        // Pool datar: key dari dua custom dalam satu list dengan owner_name.
        for (name, prefix) in [("FlatA", "flata"), ("FlatB", "flatb")] {
            let v: Value = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
                .json(&json!({"name":name,"prefix":prefix,"base_url":up,"api_key":"",
                    "format":"openai","models":["m1"],"headers":{},"enabled":true}))
                .send().await.unwrap().json().await.unwrap();
            let owner = format!("custom:{}", v["id"].as_i64().unwrap());
            let r = c.post(format!("{}/api/pool/{}/keys/bulk", base, owner)).header(auth.0, auth.1)
                .json(&json!({"text":"sk-dummy-flat"})).send().await.unwrap();
            assert_eq!(r.status(), 200);
        }
        let v: Value = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let keys = v["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|k| k["owner_name"].is_string() && k["masked"].is_string()));
        assert_eq!(v["groups"].as_array().unwrap().len(), 2);
    }
    #[tokio::test]
    async fn regression_settings_combo_tanpa_export() {
        let db = tmp_db("misc");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", "Bearer sk-test-local");
        let r = c.put(format!("{}/api/settings", base)).header(auth.0, auth.1)
            .json(&json!({"rtk_enabled":false,"caveman_enabled":true,"ponytail_enabled":false,"round_robin":true,"headroom_enabled":true,"headroom_url":"http://127.0.0.1:9999"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/settings", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["caveman_enabled"], true);
        assert_eq!(v["rtk_enabled"], false);
        assert_eq!(v["ponytail_enabled"], false);
        assert!(v.get("headroom_enabled").is_none() && v.get("headroom_url").is_none()
            && v.get("round_robin").is_none(), "field terhapus bocor: {}", v);
        let r = c.post(format!("{}/api/custom-providers", base2)).header(auth.0, auth.1)
            .json(&json!({"name":"HematKu","prefix":"hematku","base_url":"https://api.contoh.com/v1",
                "api_key":"","format":"openai","models":["big-pickle"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let r = c.post(format!("{}/api/combos", base2)).header(auth.0, auth.1)
            .json(&json!({"name":"hemat","members":["hematku/big-pickle"],"strategy":"fallback"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/combos", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v.as_array().unwrap().len(), 1);
        let v: Value = c.get(format!("{}/api/usage", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v.get("total_requests").is_some());
        let r = c.get(format!("{}/api/custom-providers", base2)).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }

    #[tokio::test]
    async fn regression_responses_api_and_model_validation() {
        // Mock upstream OpenAI-compatible dengan tool call.
        let upstream = Router::new()
            .route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
                if b.get("tools").is_some() {
                    Json(json!({"id":"chatcmpl-mock","model":b["model"],
                        "choices":[{"message":{"role":"assistant","content":null,
                            "tool_calls":[{"id":"call_1","type":"function","function":{"name":"cek_cuaca","arguments":"{\"kota\":\"Jakarta\"}"}}]},
                            "finish_reason":"tool_calls"}],
                        "usage":{"prompt_tokens":5,"completion_tokens":7}}))
                } else {
                    Json(json!({"id":"chatcmpl-mock","model":b["model"],
                        "choices":[{"message":{"role":"assistant","content":"halo responses"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":3,"completion_tokens":4}}))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let up = format!("http://{}/v1", up_addr);
        let db = tmp_db("responses");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", "Bearer sk-test-local");
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock","prefix":"mockku","base_url":up,"api_key":"sk-dummy",
                "format":"openai","models":["mock-1"],"headers":{},"enabled":true})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        // Non-stream, input string + instructions.
        let v: Value = c.post(format!("{}/v1/responses", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mockku/mock-1","instructions":"Jawab singkat","input":"hai"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["object"], "response");
        assert_eq!(v["status"], "completed");
        assert_eq!(v["output"][0]["type"], "message");
        assert_eq!(v["output"][0]["content"][0]["type"], "output_text");
        assert_eq!(v["output"][0]["content"][0]["text"], "halo responses");
        assert_eq!(v["usage"]["input_tokens"], 3);
        assert_eq!(v["usage"]["output_tokens"], 4);
        // Input array + tools -> function_call item.
        let v: Value = c.post(format!("{}/v1/responses", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mockku/mock-1",
                "input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"cuaca?"}]}],
                "tools":[{"type":"function","name":"cek_cuaca","description":"cek",
                    "parameters":{"type":"object","properties":{"kota":{"type":"string"}}}}]}))
            .send().await.unwrap().json().await.unwrap();
        let fc = v["output"].as_array().unwrap().iter().find(|i| i["type"] == "function_call")
            .expect("function_call item ada");
        assert_eq!(fc["name"], "cek_cuaca");
        assert_eq!(fc["call_id"], "call_1");
        assert!(fc["arguments"].as_str().unwrap().contains("Jakarta"));
        // Streaming SSE event Responses.
        let r = c.post(format!("{}/v1/responses", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mockku/mock-1","input":"hai","stream":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let text = r.text().await.unwrap();
        assert!(text.contains("response.created"), "stream: {}", text);
        assert!(text.contains("response.output_text.delta"));
        assert!(text.contains("halo responses"));
        assert!(text.contains("response.completed"));
        // Model tidak aktif: model_not_found di responses dan chat.
        for path in ["/v1/responses", "/v1/chat/completions"] {
            let body = if path.ends_with("responses") {
                json!({"model":"oc/union-alpha","input":"hai"})
            } else {
                json!({"model":"oc/union-alpha","messages":[{"role":"user","content":"hai"}]})
            };
            let r = c.post(format!("{}{}", base, path)).header(auth.0, auth.1)
                .json(&body).send().await.unwrap();
            assert_eq!(r.status(), 404, "{}", path);
            let v: Value = r.json().await.unwrap();
            assert_eq!(v["error"]["code"], "model_not_found", "{}: {}", path, v);
        }
        // Hanya model custom yang tampil; prefix lama tidak dikenal.
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter()
            .filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["mockku/mock-1"]);
        let r = c.get(format!("{}/v1/models/mockku/mock-1", base)).header(auth.0, auth.1)
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let r = c.get(format!("{}/v1/models/oc/union-alpha", base)).header(auth.0, auth.1)
            .send().await.unwrap();
        assert_eq!(r.status(), 404);
    }

    fn mock_target(provider: &str, format: &str, base: &str, model: &str) -> Target {
        Target { provider_id: provider.into(), display: provider.into(), prefix: "x".into(),
            base_url: base.into(), format: format.into(),
            model: model.into(), extra_headers: HashMap::new(), exact_media_url: false,
 }
    }
    #[test]
    fn regression_upstream_url_per_format() {
        let body = json!({"messages":[{"role":"user","content":"hai"}]});
        // Gemini custom sudah /v1beta/models, tidak boleh dobel.
        let (url, _) = upstream_request(&mock_target("gemini", "gemini",
            "https://generativelanguage.googleapis.com/v1beta/models", "gemini-x"), &body);
        assert_eq!(url, "https://generativelanguage.googleapis.com/v1beta/models/gemini-x:generateContent");
        // Ollama custom sudah /api/chat.
        let (url, _) = upstream_request(&mock_target("ollama", "ollama", "https://ollama.com/api/chat", "llama"), &body);
        assert_eq!(url, "https://ollama.com/api/chat");
        let (url, _) = upstream_request(&mock_target("ollama-local", "ollama", "http://localhost:11434/api/chat", "llama"), &body);
        assert_eq!(url, "http://localhost:11434/api/chat");
        // Anthropic custom sudah /v1/messages.
        let (url, b) = upstream_request(&mock_target("anthropic", "anthropic", "https://api.anthropic.com/v1/messages", "claude-x"), &body);
        assert_eq!(url, "https://api.anthropic.com/v1/messages");
        assert_eq!(b["model"], "claude-x");
        // OpenAI custom sudah /chat/completions, model prefix dibuang.
        let (url, b) = upstream_request(&mock_target("custom:1", "openai",
            "https://api.contoh.com/v1/chat/completions", "anthropic/claude-sonnet-4.5"), &body);
        assert_eq!(url, "https://api.contoh.com/v1/chat/completions");
        assert_eq!(b["model"], "anthropic/claude-sonnet-4.5");
        // Custom base /v1 ditambah /chat/completions sekali.
        let (url, _) = upstream_request(&mock_target("custom:1", "openai", "https://api.contoh.com/v1", "m"), &body);
        assert_eq!(url, "https://api.contoh.com/v1/chat/completions");
    }
    #[test]
    fn regression_aggregate_sse_and_error_forward() {
        let sse = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"ha\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let v = aggregate_sse(sse, "m").unwrap();
        assert_eq!(v["choices"][0]["message"]["content"], "halo");
        assert_eq!(v["usage"]["prompt_tokens"], 2);
        let t = mock_target("custom:1", "openai", "https://x/v1/chat/completions", "model-x");
        let (status, body) = upstream_error_response(&t, 429,
            "{\"error\":{\"message\":\"rate limited upstream\",\"code\":\"rate_limit\",\"type\":\"rate_limit_error\"}}");
        assert_eq!(status, 429);
        assert!(body["error"]["message"].as_str().unwrap().contains("rate limited upstream"));
        assert_eq!(body["error"]["code"], "rate_limit");
        assert_eq!(body["error"]["upstream_status"], 429);
    }
    #[tokio::test]
    async fn regression_forwarding_matrix_all_formats() {
        // Mock upstream semua format dalam satu server.
        let upstream = Router::new()
            .route("/v1/chat/completions", post(|headers: HeaderMap, Json(b): Json<Value>| async move {
                let authed = headers.contains_key(header::AUTHORIZATION);
                if b["model"] == "gagal-429" {
                    return (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":{"message":"upstream rate limited","code":"rate_limit"}}))).into_response();
                }
                if b["stream"] == true {
                    let payload = "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"stream \"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"openai\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    return Response::builder().status(200).header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from(payload)).unwrap();
                }
                Json(json!({"id":"chatcmpl-mock","model":b["model"],
                    "choices":[{"message":{"role":"assistant","content":format!("openai:{}:auth={}", b["model"], authed)},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":4}})).into_response()
            }))
            .route("/v1/messages", post(|headers: HeaderMap, Json(b): Json<Value>| async move {
                let authed = headers.contains_key("x-api-key") && headers.contains_key("anthropic-version");
                Json(json!({"id":"msg_mock","type":"message","role":"assistant","model":b["model"],
                    "content":[{"type":"text","text":format!("anthropic:{}:auth={}", b["model"], authed)}],
                    "stop_reason":"end_turn","usage":{"input_tokens":5,"output_tokens":6}}))
            }))
            .route("/v1beta/models/:model_action", post(|Path(ma): Path<String>, headers: HeaderMap, Json(b): Json<Value>| async move {
                let authed = headers.contains_key("x-goog-api-key");
                let _ = b;
                Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":format!("gemini:{}:auth={}", ma, authed)}]}}],
                    "usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":8}}))
            }))
            .route("/api/chat", post(|Json(b): Json<Value>| async move {
                Json(json!({"model":b["model"],"message":{"role":"assistant","content":format!("ollama:{}", b["model"])},
                    "done":true,"prompt_eval_count":9,"eval_count":10}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let host = format!("http://{}", up_addr);
        let db = tmp_db("matrix");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", "Bearer sk-test-local");
        // Custom provider per format dengan base URL contoh.
        let customs = [
            ("MockOpenAI", "mopenai", format!("{}/v1", host), "openai", "mock-1"),
            ("MockAnthropic", "manthropic", format!("{}/v1", host), "anthropic", "mock-1"),
            ("MockGemini", "mgemini", format!("{}/v1beta/models", host), "gemini", "mock-1"),
            ("MockOllama", "mollama", format!("{}/api/chat", host), "ollama", "mock-1"),
        ];
        for (name, prefix, base_url, format, model) in &customs {
            let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
                .json(&json!({"name":name,"prefix":prefix,"base_url":base_url,"api_key":"sk-dummy",
                    "format":format,"models":[model,"gagal-429"],"headers":{},"enabled":true}))
                .send().await.unwrap();
            assert_eq!(r.status(), 200, "custom {}", prefix);
        }
        for (_, prefix, _, format, model) in &customs {
            let full = format!("{}/{}", prefix, model);
            // chat non-stream
            let v: Value = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
                .json(&json!({"model":full,"messages":[{"role":"user","content":"hai"}]}))
                .send().await.unwrap().json().await.unwrap();
            let content = v["choices"][0]["message"]["content"].as_str().unwrap_or("");
            assert!(content.starts_with(format), "chat {} -> {}", full, v);
            assert!(!content.contains("auth=false"), "auth {} -> {}", full, content);
            // chat stream
            let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
                .json(&json!({"model":full,"messages":[{"role":"user","content":"hai"}],"stream":true}))
                .send().await.unwrap();
            assert_eq!(r.status(), 200, "stream {}", full);
            let text = r.text().await.unwrap();
            assert!(text.contains("data:") && text.contains("[DONE]"), "stream {}: {}", full, text);
            // /v1/messages
            let v: Value = c.post(format!("{}/v1/messages", base)).header(auth.0, auth.1)
                .json(&json!({"model":full,"max_tokens":64,"messages":[{"role":"user","content":"hai"}]}))
                .send().await.unwrap().json().await.unwrap();
            assert_eq!(v["type"], "message", "messages {} -> {}", full, v);
            assert!(v["content"][0]["text"].as_str().unwrap_or("").starts_with(format));
            // /v1/responses
            let v: Value = c.post(format!("{}/v1/responses", base)).header(auth.0, auth.1)
                .json(&json!({"model":full,"input":"hai"}))
                .send().await.unwrap().json().await.unwrap();
            assert_eq!(v["object"], "response", "responses {} -> {}", full, v);
            assert!(v["output_text"].as_str().unwrap_or("").starts_with(format));
        }
        // Error upstream diteruskan dengan status dan pesan asli.
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mopenai/gagal-429","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429);
        let v: Value = r.json().await.unwrap();
        assert!(v["error"]["message"].as_str().unwrap().contains("upstream rate limited"), "{}", v);
        assert_eq!(v["error"]["code"], "rate_limit");
        // Combo fallback: member pertama gagal 429, kedua berhasil.
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combo-uji","members":["mopenai/gagal-429","manthropic/mock-1"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"combo-uji","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap().json().await.unwrap();
        assert!(v["choices"][0]["message"]["content"].as_str().unwrap_or("").starts_with("anthropic"), "combo -> {}", v);
        // Model aktif semua custom tampil.
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
        for (_, prefix, _, _, model) in &customs {
            assert!(ids.contains(&format!("{}/{}", prefix, model).as_str()), "aktif {}/{}", prefix, model);
        }
        assert!(ids.contains(&"combo-uji"));
    }

    #[tokio::test]
    async fn regression_active_models_no_deadlock_custom_cache() {
        let db = tmp_db("deadlock");
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Ku','ku','https://api.contoh.com/v1','','openai','[\"m1\"]','{}',1)", []).unwrap();
            let cid = conn.last_insert_rowid();
            pool_insert(&conn, &format!("custom:{}", cid), "Ku", None, "sk-dummy", 0, 0).unwrap();
        }
        let base = spawn(st).await;
        let c = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().unwrap();
        let v: Value = c.get(format!("{}/v1/models", base))
            .header("Authorization", "Bearer sk-test-local")
            .send().await.expect("tidak deadlock").json().await.unwrap();
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["ku/m1"]);
    }

    fn pool_key_fixture(id: i64, priority: i64) -> PoolKey {
        PoolKey { id, owner: "uji".into(), label: format!("K{}", id), api_key: format!("sk-{}", id),
            enabled: true, priority, rate_limit_rpm: 0, cooldown_until: 0, fail_count: 0,
            last_error: String::new(), last_used_at: 0, minute_bucket: 0, minute_count: 0,
            today_requests: 0, today_errors: 0, today_tokens: 0, avg_latency_ms: 0, reserved: false }
    }
    #[test]
    fn pool_strategies_and_cooldown_classes() {
        let keys = vec![pool_key_fixture(1, 0), pool_key_fixture(2, 0), pool_key_fixture(3, 0)];
        // Round-robin sticky 2: urutan kepala 1,1,2,2,3
        let mut state = (0i64, 0i64);
        let heads: Vec<i64> = (0..5).map(|_| order_pool_keys(keys.clone(), "round_robin", 2, &mut state, 7)[0].id).collect();
        assert_eq!(heads, vec![1, 1, 2, 2, 3]);
        // Quota: token hari ini paling sedikit duluan.
        let mut q = keys.clone(); q[0].today_tokens = 900; q[1].today_tokens = 10; q[2].today_tokens = 500;
        assert_eq!(order_pool_keys(q, "quota", 1, &mut (0, 0), 1)[0].id, 2);
        // Latency: rata-rata terendah duluan di antara yang sudah pernah dipakai.
        let mut l = keys.clone(); l[0].avg_latency_ms = 800; l[1].avg_latency_ms = 120; l[2].avg_latency_ms = 400;
        assert_eq!(order_pool_keys(l, "latency", 1, &mut (0, 0), 1)[0].id, 2);
        // Weighted random: semua key tetap ada, tidak hilang.
        let w = order_pool_keys(keys.clone(), "weighted_random", 1, &mut (0, 0), 42);
        assert_eq!(w.len(), 3);
        // Priority: urutan SQL dipertahankan.
        assert_eq!(order_pool_keys(keys, "priority", 1, &mut (0, 0), 1)[0].id, 1);
        // Cooldown per jenis error, tidak ada mati permanen.
        assert!(cooldown_secs(401, 0) >= 3600);
        assert!(cooldown_secs(402, 0) > cooldown_secs(401, 0));
        assert!(cooldown_secs(500, 0) < cooldown_secs(429, 0) || cooldown_secs(500, 0) <= 60);
        assert_eq!(cooldown_secs(400, 0), 0);
        assert_eq!(mask_key("sk-or-v1-1234567890abcd"), "sk-••••••••cd");
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(1767225600), "2026-01-01");
    }
    #[tokio::test]
    async fn regression_pool_bulk_mask_reveal_and_rotation() {
        // Mock upstream: key pertama 429 dengan Retry-After, key lain sukses.
        let upstream = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"mock-1"}]})) }))
            .route("/v1/chat/completions", post(|headers: HeaderMap, Json(b): Json<Value>| async move {
                let auth = headers.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                if auth.contains("key-satu") {
                    return (StatusCode::TOO_MANY_REQUESTS,
                        [(header::RETRY_AFTER, "120")],
                        Json(json!({"error":{"message":"rate limited","code":"rate_limit"}}))).into_response();
                }
                Json(json!({"id":"chatcmpl-mock","model":b["model"],
                    "choices":[{"message":{"role":"assistant","content":format!("ok via {}", auth)},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":2,"completion_tokens":3}})).into_response()
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let up = format!("http://{}/v1", up_addr);
        let db = tmp_db("pool");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        // Custom provider tanpa key, lalu pool diisi massal.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"PoolKu","prefix":"poolku","base_url":up,"api_key":"",
                "format":"openai","models":["mock-1"],"headers":{},"enabled":true})).send().await.unwrap();
        let status = r.status();
        let body: Value = r.json().await.unwrap();
        assert_eq!(status, 200, "tambah custom pool: {}", body);
        let cid = body["id"].as_i64().unwrap();
        let owner = format!("custom:{}", cid);
        // Bulk: key saja (nama otomatis), nama|key, duplikat, baris kosong.
        let v: Value = c.post(format!("{}/api/pool/{}/keys/bulk", base, owner)).header(auth.0, auth.1)
            .json(&json!({"text":"sk-key-satu-1234567890\ncadangan|sk-key-dua-1234567890\nsk-key-satu-1234567890\n\nsk-key-tiga-1234567890\n"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["added"], 3, "{}", v);
        assert_eq!(v["duplicates"], 1);
        assert_eq!(v["empty"], 1);
        assert_eq!(v["results"][0]["label"], "PoolKu 1");
        assert_eq!(v["results"][1]["label"], "cadangan");
        assert_eq!(v["results"][3]["label"], "PoolKu 3");
        // Daftar pool: key utuh TIDAK boleh muncul, tersamar 3 awal 2 akhir.
        let text = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1)
            .send().await.unwrap().text().await.unwrap();
        assert!(!text.contains("sk-key-satu-1234567890"), "key utuh bocor di daftar pool");
        assert!(text.contains("sk-••••••••90"), "{}", text);
        let v: Value = serde_json::from_str(&text).unwrap();
        let group = &v["groups"][0];
        assert_eq!(group["total"], 3);
        assert_eq!(group["healthy"], 3);
        let first_id = group["keys"][0]["id"].as_i64().unwrap();
        // Reveal hanya endpoint khusus.
        let v: Value = c.get(format!("{}/api/pool/keys/{}/reveal", base, first_id)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["api_key"], "sk-key-satu-1234567890");
        let r = c.get(format!("{}/api/pool/keys/{}/reveal", base, first_id)).send().await.unwrap();
        assert_eq!(r.status(), 401);
        // Chat: key pertama 429 masuk cooldown Retry-After, key kedua melayani.
        let v: Value = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"poolku/mock-1","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap().json().await.unwrap();
        assert!(v["choices"][0]["message"]["content"].as_str().unwrap().contains("key-dua"), "{}", v);
        let v: Value = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let k1 = &v["groups"][0]["keys"][0];
        assert_eq!(k1["status"], "istirahat");
        assert!(k1["cooldown_secs"].as_i64().unwrap() > 60, "Retry-After dihormati: {}", k1);
        assert_eq!(k1["today"]["requests"], 1);
        assert_eq!(k1["today"]["errors"], 1);
        let k2 = &v["groups"][0]["keys"][1];
        assert_eq!(k2["today"]["tokens"], 5);
        // Bangunkan manual, tes manual, edit, strategi, hapus.
        let r = c.post(format!("{}/api/pool/keys/{}/wake", base, first_id)).header(auth.0, auth.1)
            .json(&json!({})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.post(format!("{}/api/pool/{}/test-all", base, owner)).header(auth.0, auth.1)
            .json(&json!({})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 3);
        assert!(v["results"].as_array().unwrap().iter().all(|r| r["ok"] == true));
        let r = c.put(format!("{}/api/pool/{}/settings", base, owner)).header(auth.0, auth.1)
            .json(&json!({"strategy":"round_robin","sticky":2})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let r = c.put(format!("{}/api/pool/keys/{}", base, first_id)).header(auth.0, auth.1)
            .json(&json!({"label":"utama","priority":0,"rate_limit_rpm":30})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        // Restart: pool persisten.
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/pool", base2)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["groups"][0]["total"], 3);
        assert_eq!(v["groups"][0]["strategy"], "round_robin");
        assert_eq!(v["groups"][0]["keys"][0]["label"], "utama");
    }
    #[tokio::test]
    async fn regression_pool_migration_and_all_cooldown_combo() {
        // DB lama: key di provider_keys dan custom api_key, belum ada pool.
        let db = tmp_db("pool-migrasi");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT);
                CREATE TABLE provider_keys(provider_id TEXT, api_key TEXT, priority INTEGER DEFAULT 0, cooldown_until INTEGER DEFAULT 0, fail_count INTEGER DEFAULT 0, PRIMARY KEY(provider_id, api_key));
                CREATE TABLE custom_providers(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, prefix TEXT UNIQUE, base_url TEXT, api_key TEXT, format TEXT, models TEXT, headers TEXT, enabled INTEGER DEFAULT 1);
                CREATE TABLE combos(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE, members TEXT, strategy TEXT);
                CREATE TABLE usage(id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER, provider TEXT, model TEXT, status INTEGER, latency_ms INTEGER, tokens_in INTEGER DEFAULT 0, tokens_out INTEGER DEFAULT 0);
                CREATE TABLE cookies(provider_id TEXT PRIMARY KEY, cookie TEXT);
                INSERT INTO provider_keys VALUES('openrouter','sk-lama-1',0,0,0);
                INSERT INTO provider_keys VALUES('openrouter','sk-lama-2',1,0,0);
                INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled)
                  VALUES('LamaKu','lamaku','https://api.contoh.com/v1','sk-custom-lama','openai','[\"m1\"]','{}',1);").unwrap();
        }
        let st = test_state(&db);
        let groups = pool_groups(&st);
        assert_eq!(groups.len(), 2, "{:?}", groups);
        let total: u64 = groups.iter().map(|g| g["total"].as_u64().unwrap()).sum();
        assert_eq!(total, 3, "semua key lama masuk pool");
        // Migrasi idempoten: init ulang tidak menggandakan.
        let st2 = test_state(&db);
        let total2: u64 = pool_groups(&st2).iter().map(|g| g["total"].as_u64().unwrap()).sum();
        assert_eq!(total2, 3);
        // Semua key cooldown: error jelas berisi kapan bangun, combo lanjut member berikut.
        {
            let conn = lock_db(&st);
            conn.execute("UPDATE pool_keys SET cooldown_until=?1, enabled=1 WHERE owner LIKE 'custom:%' AND label LIKE 'openrouter%'",
                params![now_secs() + 600]).unwrap();
        }
        let legacy_owner = groups.iter().find(|g| g["name"] == "openrouter")
            .map(|g| g["owner"].as_str().unwrap().to_string()).unwrap();
        let target = Target { provider_id: legacy_owner, display: "openrouter".into(),
            prefix: "openrouter".into(), base_url: "https://api.contoh.com/v1".into(),
            format: "openai".into(), model: "x".into(),
            extra_headers: HashMap::new(), exact_media_url: false };
        let pick = pick_pool(&st, &target);
        assert!(pick.keys.is_empty());
        assert_eq!(pick.total, 2);
        assert!(pick.wake_at.unwrap() > now_secs());
        // Statistik retensi: baris lebih tua dari 30 hari dibersihkan saat init.
        {
            let conn = lock_db(&st);
            let kid: i64 = conn.query_row("SELECT id FROM pool_keys LIMIT 1", [], |r| r.get(0)).unwrap();
            conn.execute("INSERT INTO pool_stats(key_id,day,requests) VALUES(?1,'2020-01-01',5)", params![kid]).unwrap();
        }
        let st3 = test_state(&db);
        let old: i64 = { let conn = lock_db(&st3);
            conn.query_row("SELECT COUNT(*) FROM pool_stats WHERE day='2020-01-01'", [], |r| r.get(0)).unwrap() };
        assert_eq!(old, 0);
    }
    #[tokio::test]
    async fn features_gateway_quota_usage_health_log() {
        let db=tmp_db("features"); let base=spawn(test_state(&db)).await;
        let c=reqwest::Client::new(); let auth=("Authorization",concat!("Bearer sk-","test-local"));
        // Buat key gateway terbatas model.
        let v:Value=c.post(format!("{}/api/gateway-keys",base)).header(auth.0,auth.1)
            .json(&json!({"name":"aplikasi","limit_tokens":1000,"period":"monthly",
                "allowed_models":["oc/model-x"],"allowed_providers":["oc"]}))
            .send().await.unwrap().json().await.unwrap();
        let gw_key=v["api_key"].as_str().unwrap_or_else(||panic!("create gateway gagal: {}",v)).to_string(); let gw_id=v["id"].as_i64().unwrap();
        assert!(gw_key.starts_with("sk-gw-"));
        // Daftar tidak membocorkan key utuh, reveal terautentikasi bisa.
        let v:Value=c.get(format!("{}/api/gateway-keys",base)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert!(!v.to_string().contains(&gw_key));
        assert_eq!(v["items"][0]["name"],"aplikasi");
        let v:Value=c.get(format!("{}/api/gateway-keys/{}/reveal",base,gw_id)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["api_key"],gw_key);
        // Model tidak diizinkan ditolak jelas, key gateway tidak bisa akses dashboard API.
        let r=c.post(format!("{}/v1/chat/completions",base)).header("Authorization",format!("Bearer {}",gw_key))
            .json(&json!({"model":"openrouter/x","messages":[{"role":"user","content":"hai"}]})).send().await.unwrap();
        assert_eq!(r.status(),403);
        let r=c.get(format!("{}/api/status",base)).header("Authorization",format!("Bearer {}",gw_key)).send().await.unwrap();
        assert_eq!(r.status(),401);
        // Pause lalu pakai ditolak, aktifkan lagi.
        c.post(format!("{}/api/gateway-keys/{}/pause",base,gw_id)).header(auth.0,auth.1)
            .json(&json!({"enabled":false})).send().await.unwrap();
        let r=c.get(format!("{}/v1/models",base)).header("Authorization",format!("Bearer {}",gw_key)).send().await.unwrap();
        assert_eq!(r.status(),403);
        c.post(format!("{}/api/gateway-keys/{}/pause",base,gw_id)).header(auth.0,auth.1)
            .json(&json!({"enabled":true})).send().await.unwrap();
        // Pricing dan analytics.
        let r=c.put(format!("{}/api/pricing",base)).header(auth.0,auth.1)
            .json(&json!({"idr_rate":16000,"items":[{"provider":"openrouter","model":"openai/gpt-4o-mini",
                "input_usd_per_1m":0.15,"output_usd_per_1m":0.6}]})).send().await.unwrap();
        assert_eq!(r.status(),200);
        let v:Value=c.get(format!("{}/api/usage/analytics",base)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["idr_rate"],16000.0); assert!(v["pricing"].as_array().unwrap().len()>=1);
        assert!(v.get("by_day").is_some() && v.get("by_gateway_key").is_some());
        // Quota tanpa key pool: items kosong, refresh tidak error.
        let v:Value=c.post(format!("{}/api/quota/refresh",base)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["items"].is_array());
        // Health check-all tanpa key dan log kosong lalu hapus.
        let v:Value=c.post(format!("{}/api/health/check-all",base)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["total"],0);
        let v:Value=c.get(format!("{}/api/logs?limit=10",base)).header(auth.0,auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["items"].is_array());
        let r=c.delete(format!("{}/api/logs",base)).header(auth.0,auth.1).send().await.unwrap();
        assert_eq!(r.status(),200);
        // Endpoint lama sudah dihapus total.
        for (method,path) in [("PUT","/api/provider-config/azure"),("GET","/api/provider-config/azure"),
                              ("GET","/api/providers"),("POST","/api/providers/azure/key"),
                              ("POST","/api/providers/azure/cookie")] {
            let req = match method { "PUT" => c.put(format!("{}{}",base,path)),
                "POST" => c.post(format!("{}{}",base,path)), _ => c.get(format!("{}{}",base,path)) };
            let r=req.header(auth.0,auth.1).json(&json!({})).send().await.unwrap();
            assert_eq!(r.status(),404,"{} {}",method,path);
        }
    }

    // ===== Regression v0.6.0 hasil full review =====
    #[test]
    fn v060_key_unik_urandom() {
        let mut set = std::collections::HashSet::new();
        for _ in 0..2000 { assert!(set.insert(gen_key())); assert!(set.insert(rand_base62(40))); }
        assert!(gen_key().len() >= 40);
    }
    #[tokio::test]
    async fn v060_quota_health_custom_tidak_deadlock() {
        let db = tmp_db("v060-deadlock"); let st = test_state(&db);
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Ku','ku','https://api.contoh.com/v1','','openai','[\"m1\"]','{}',1)", []).unwrap();
          let cid = conn.last_insert_rowid();
          conn.execute("INSERT INTO pool_keys(owner,label,api_key) VALUES(?1,'Ku 1','sk-x')", params![format!("custom:{}", cid)]).unwrap();
          let kid = conn.last_insert_rowid();
          conn.execute("INSERT INTO quota_cache(owner,key_id,label,available,checked_at) VALUES(?1,?2,'Ku 1',0,?3)", params![format!("custom:{}", cid), kid, now_secs()]).unwrap();
          conn.execute("INSERT INTO health_results(owner,key_id,label,ok,checked_at) VALUES(?1,?2,'Ku 1',1,?3)", params![format!("custom:{}", cid), kid, now_secs()]).unwrap();
        }
        let st2 = st.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send((quota_items(&st2).len(), health_items(&st2).len())); });
        let got = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("quota/health deadlock");
        assert_eq!(got, (1, 1));
        // Refresh quota/health juga tidak boleh mati.
        let base = spawn(st).await; let c = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().unwrap();
        let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        let r = c.post(format!("{}/api/quota/refresh", base)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap(); assert_eq!(v["items"][0]["name"], "Ku");
    }
    #[tokio::test]
    async fn v060_hapus_pool_tidak_bangkit_restart_dan_list_redaksi() {
        let db = tmp_db("v060-pool"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        // Custom dengan header sensitif.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Ku","prefix":"ku060","base_url":"https://api.contoh.com/v1","api_key":"sk-custom-rahasia",
              "format":"openai","models":["m1"],"headers":{"Authorization":"Bearer header-rahasia","X-Api-Key":"k2","X-Biasa":"ok"},"enabled":true}))
            .send().await.unwrap(); assert_eq!(r.status(), 200);
        let cid = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        // List custom tidak membocorkan header sensitif utuh.
        let text = c.get(format!("{}/api/custom-providers", base)).header(auth.0, auth.1).send().await.unwrap().text().await.unwrap();
        assert!(!text.contains("header-rahasia") && !text.contains("sk-custom-rahasia"), "list bocor: {}", text);
        // Hapus satu-satunya key pool custom, restart, tetap hilang.
        let v: Value = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let kid = v["groups"][0]["keys"][0]["id"].as_i64().unwrap();
        assert_eq!(v["groups"][0]["owner"], format!("custom:{}", cid));
        let r = c.delete(format!("{}/api/pool/keys/{}", base, kid)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/pool", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["groups"].as_array().unwrap().len(), 0, "key bangkit lagi: {}", v);
        let v: Value = c.get(format!("{}/api/custom-providers", base2)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v[0]["has_key"], false);
    }
    #[tokio::test]
    async fn v060_media_bypass_gateway_dan_atribusi() {
        // Mock upstream embeddings.
        let upstream = Router::new().route("/v1/embeddings", post(|Json(b): Json<Value>| async move {
            Json(json!({"object":"list","model":b["model"],"data":[{"embedding":[0.1]}],
                "usage":{"prompt_tokens":11,"total_tokens":11}})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("v060-media"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock","prefix":"mock060","base_url":up,"api_key":"sk-dummy","format":"openai","models":["emb-1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"terbatas","allowed_providers":["oc"],"allowed_models":["oc/x"]}))
            .send().await.unwrap().json().await.unwrap();
        let gw = v["api_key"].as_str().unwrap().to_string(); let gw_id = v["id"].as_i64().unwrap();
        // Model kosong tapi provider diisi: tidak boleh bypass.
        let r = c.post(format!("{}/v1/embeddings", base)).header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"provider":"mock060","input":"hai"})).send().await.unwrap();
        assert_eq!(r.status(), 403, "media bypass lolos");
        // Key gateway yang mengizinkan provider ini: usage teratribusi.
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"boleh","allowed_providers":["mock060"]}))
            .send().await.unwrap().json().await.unwrap();
        let gw2 = v["api_key"].as_str().unwrap().to_string(); let gw2_id = v["id"].as_i64().unwrap();
        let r = c.post(format!("{}/v1/embeddings", base)).header("Authorization", format!("Bearer {}", gw2))
            .json(&json!({"provider":"mock060","input":"hai"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let row = v["items"].as_array().unwrap().iter().find(|i| i["id"] == gw2_id).unwrap();
        assert!(row["used_tokens"].as_i64().unwrap() >= 11, "usage media tidak teratribusi: {}", row);
        let _ = gw_id;
    }
    #[tokio::test]
    async fn v060_streaming_usage_tercatat_dan_limit() {
        let upstream = Router::new().route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
            assert_eq!(b["stream_options"]["include_usage"], true, "wajib minta include_usage: {}", b);
            Response::builder().header("content-type", "text/event-stream").body(Body::from(
                "data: {\"id\":\"x\",\"choices\":[{\"delta\":{\"content\":\"halo\"},\"finish_reason\":null}]}\n\n\
                 data: {\"id\":\"x\",\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":5}}\n\n\
                 data: [DONE]\n\n")).unwrap()
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("v060-stream"); let st = test_state(&db); let base = spawn(st.clone()).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock","prefix":"str060","base_url":up,"api_key":"sk-dummy","format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"limit","limit_tokens":50})).send().await.unwrap().json().await.unwrap();
        let gw = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/chat/completions", base)).header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"str060/m1","stream":true,"max_tokens":5,"messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let text = r.text().await.unwrap(); assert!(text.contains("halo"));
        // Usage akhir stream tercatat 25, request berikutnya kena limit.
        let mut used = 0;
        for _ in 0..20 { tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let conn = lock_db(&st);
            used = conn.query_row("SELECT COALESCE(SUM(tokens_in+tokens_out),0) FROM usage", [], |r| r.get::<_, i64>(0)).unwrap_or(0);
            if used >= 25 { break; } }
        assert_eq!(used, 25, "usage streaming tidak tercatat");
        let r = c.post(format!("{}/v1/chat/completions", base)).header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"str060/m1","stream":true,"max_tokens":30,"messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429);
    }
    #[tokio::test]
    async fn v060_konkurensi_gateway_direservasi() {
        let upstream = Router::new().route("/v1/chat/completions", post(|| async {
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            Json(json!({"id":"x","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":3,"completion_tokens":4}})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("v060-conc"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock","prefix":"conc060","base_url":up,"api_key":"sk-dummy","format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"limit","limit_tokens":100})).send().await.unwrap().json().await.unwrap();
        let gw = v["api_key"].as_str().unwrap().to_string();
        let mk = |c: reqwest::Client, base: String, gw: String| async move {
            c.post(format!("{}/v1/chat/completions", base)).header("Authorization", format!("Bearer {}", gw))
                .json(&json!({"model":"conc060/m1","max_tokens":60,"messages":[{"role":"user","content":"hai"}]}))
                .send().await.unwrap().status().as_u16() };
        let (a, b) = tokio::join!(mk(c.clone(), base.clone(), gw.clone()), mk(c.clone(), base.clone(), gw.clone()));
        let mut codes = vec![a, b]; codes.sort();
        assert_eq!(codes, vec![200, 429], "konkurensi tanpa reservasi lolos dua-duanya");
    }
    #[test]
    fn v060_validasi_dan_adversarial_unit() {
        // Percent-encode segmen model, tolak userinfo/fragment.
        assert_eq!(encode_segment("../../etc?x=1#y"), "..%2F..%2Fetc%3Fx%3D1%23y");
        assert!(validate_base_url("https://user:pass@api.contoh.com/v1").is_err());
        assert!(validate_base_url("https://api.contoh.com/v1#frag").is_err());
        assert!(validate_base_url("https://api.contoh.com/v1").is_ok());
        // Retry-After clamp 1 jam, hanya 429/503.
        assert_eq!(parse_retry_after(Some("999999"), 429), Some(3600));
        assert_eq!(parse_retry_after(Some("30"), 500), None);
        // Tool call index jahat tidak OOM.
        let sse = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":100000000,\"id\":\"c\",\"function\":{\"name\":\"f\",\"arguments\":\"{}\"}}]}}]}\n\n";
        let v = aggregate_sse(sse, "m").unwrap();
        assert!(v["choices"][0]["message"]["tool_calls"].as_array().unwrap().len() <= 65);
        // SSE error event = kegagalan, bukan sukses palsu.
        assert!(aggregate_sse("data: {\"error\":{\"message\":\"boom\"}}\n\n", "m").is_none());
        // Redaksi pola key di error upstream.
        let t = mock_target("custom:1", "openai", "https://x/v1", "m");
        let (_, body) = upstream_error_response(&t, 401, "{\"error\":{\"message\":\"key sk-abcdefghijklmnop123456 salah\"}}");
        assert!(!body.to_string().contains("sk-abcdefghijklmnop123456"));
        // HMAC vector RFC 4231 kasus 1.
        assert_eq!(hex_bytes(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
        // Dashboard: expires epoch detik, fmt aman, toast generik.
        assert!(dashboard_html().contains("Math.floor(new Date(expires).getTime() / 1000)"));
        assert!(!dashboard_html().contains("toast(\"Tersalin: \" + text"));
        assert!(!dashboard_html().contains("\u{2014}"), "em dash dilarang");
    }
    #[tokio::test]
    async fn v060_gateway_expires_validasi_status_healthz_deeplink() {
        let db = tmp_db("v060-gw"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        let exp = now_secs() + 86400;
        let r = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"exp","expires_at":exp,"limit_tokens":10,"period":"monthly"}))
            .send().await.unwrap(); assert_eq!(r.status(), 200);
        let id = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        let r = c.put(format!("{}/api/gateway-keys/{}", base, id)).header(auth.0, auth.1)
            .json(&json!({"name":"exp2","expires_at":exp,"limit_tokens":-5,"period":"monthly"}))
            .send().await.unwrap(); assert_eq!(r.status(), 400, "limit negatif harus ditolak");
        let r = c.put(format!("{}/api/gateway-keys/{}", base, id)).header(auth.0, auth.1)
            .json(&json!({"name":"exp2","expires_at":exp,"period":"ngawur"}))
            .send().await.unwrap(); assert_eq!(r.status(), 400, "period ngawur harus ditolak");
        let v: Value = c.get(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["items"][0]["expires_at"], exp);
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v.get("custom_providers_active").is_some(), "custom_providers_active hilang: {}", v);
        let r = c.get(format!("{}/healthz", base)).send().await.unwrap(); assert_eq!(r.status(), 200);
        for path in ["/providers", "/quota", "/pool", "/gateway", "/custom", "/combos", "/usage", "/logs", "/settings"] {
            let r = c.get(format!("{}{}", base, path)).send().await.unwrap();
            assert_eq!(r.status(), 200, "deep link {}", path);
        }
        // Host bukan loopback ditolak (DNS rebinding).
        let r = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .header("host", "jahat.contoh.com").send().await.unwrap();
        assert_eq!(r.status(), 403);
        // Header keamanan ada.
        let r = c.get(format!("{}/dashboard", base)).send().await.unwrap();
        assert!(r.headers().contains_key("content-security-policy"));
        assert!(r.headers().contains_key("x-frame-options"));
    }
    #[tokio::test]
    async fn v060_body_besar_dan_multipart_transcription() {
        let upstream = Router::new()
            .route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
                Json(json!({"id":"x","model":b["model"],"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1}})) }))
            .route("/v1/audio/transcriptions", post(|headers: HeaderMap, body: axum::body::Bytes| async move {
                assert!(headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").contains("multipart/form-data"));
                assert!(body.windows(5).any(|w| w == b"audio"), "multipart raw harus diteruskan");
                Json(json!({"text":"halo transkrip"})) }))
            .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("v060-body"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Mock","prefix":"big060","base_url":up,"api_key":"sk-dummy","format":"openai","models":["m1","whisper-1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        // Body chat 4MB tidak boleh 413.
        let big = "x".repeat(4 * 1024 * 1024);
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"big060/m1","messages":[{"role":"user","content":big}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "body besar ditolak");
        // Multipart raw transcription, model dari field form.
        let boundary = "----v060boundary";
        let payload = format!("--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nbig060/whisper-1\r\n--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\naudio-bytes\r\n--{b}--\r\n", b = boundary);
        let r = c.post(format!("{}/v1/audio/transcriptions", base)).header(auth.0, auth.1)
            .header("content-type", format!("multipart/form-data; boundary={}", boundary))
            .body(payload).send().await.unwrap();
        assert_eq!(r.status(), 200, "multipart transcription gagal");
        let v: Value = r.json().await.unwrap(); assert_eq!(v["text"], "halo transkrip");
    }
    #[tokio::test]
    async fn v060_pricing_config_dan_input_jahat() {
        let db = tmp_db("v060-pricing"); let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new(); let auth = ("Authorization", concat!("Bearer sk-", "test-local"));
        // Update custom menimpa prefix custom lain harus ditolak.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Ku","prefix":"imp060","base_url":"https://api.contoh.com/v1","api_key":"sk-1","format":"openai","models":["m1"],"headers":{},"enabled":false}))
            .send().await.unwrap(); let cid = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Lain","prefix":"lain060","base_url":"https://api.contoh.com/v1","api_key":"sk-2","format":"openai","models":["m2"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let r = c.put(format!("{}/api/custom-providers/{}", base, cid)).header(auth.0, auth.1)
            .json(&json!({"name":"Ku","prefix":"lain060","base_url":"https://api.contoh.com/v1","api_key":"","format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap(); assert_eq!(r.status(), 400, "timpa prefix custom lain lolos");
        // Pricing + provider config tersimpan; export/import sudah dihapus.
        c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"idr_rate":17000,"items":[{"provider":"imp060","model":"m1","input_usd_per_1m":1.0,"output_usd_per_1m":2.0}]}))
            .send().await.unwrap();
        let r = c.put(format!("{}/api/provider-config/azure", base)).header(auth.0, auth.1)
            .json(&json!({"config":{}})).send().await.unwrap();
        assert_eq!(r.status(), 404);
        let v: Value = c.get(format!("{}/api/usage/analytics", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["idr_rate"], 17000.0);
        // Prefix custom dinormalisasi ke custom:id saat simpan.
        assert!(v["pricing"].as_array().unwrap().iter()
            .any(|p| p["provider"] == format!("custom:{}", cid)));
        // Hapus baris pricing benar-benar terhapus backend.
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[],"delete_items":[{"provider":"imp060","model":"m1"}]}))
            .send().await.unwrap(); assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/usage/analytics", base)).header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(!v["pricing"].as_array().unwrap().iter()
            .any(|p| p["provider"] == format!("custom:{}", cid)));
        // Harga negatif ditolak.
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[{"provider":"x","model":"y","input_usd_per_1m":-1.0,"output_usd_per_1m":0.0}]}))
            .send().await.unwrap(); assert_eq!(r.status(), 400);
    }
    #[test]
    fn v060_pool_rpm_reservasi_atomik_dan_biaya_tak_dikenal() {
        let db = tmp_db("v060-rpm"); let st = test_state(&db);
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO pool_keys(owner,label,api_key,rate_limit_rpm) VALUES('openrouter','OR 1','sk-1',1)", []).unwrap(); }
        let target = mock_target("openrouter", "openai", "https://openrouter.ai/api/v1", "x");
        let first = pick_pool(&st, &target);
        assert_eq!(first.keys.len(), 1);
        let second = pick_pool(&st, &target);
        assert_eq!(second.keys.len(), 0, "RPM tidak direservasi saat pick");
        // Biaya model tak dikenal bukan nol.
        let conn = lock_db(&st);
        assert!(cost_usd_for_limit(&conn, "provider-asing", "model-asing", 1000, 1000) > 0.0);
    }

    fn tmp_dir_db(tag: &str) -> (String, String) {
        let dir = std::env::temp_dir().join(format!("9rt-{}-{}-{}", tag, std::process::id(), rand_base62(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("data.sqlite").to_string_lossy().into_owned();
        (dir.to_string_lossy().into_owned(), db)
    }
    #[tokio::test]
    async fn v070_backup_restore_rotasi() {
        let (dir, db) = tmp_dir_db("v070-backup");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Penanda keadaan awal, lalu backup manual.
        { let conn = lock_db(&st); kv_set(&conn, "penanda_v070", "awal"); }
        let v: Value = c.post(format!("{}/api/backups", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "buat backup: {}", v);
        let name = v["backup"]["name"].as_str().unwrap().to_string();
        assert!(valid_backup_name(&name));
        assert!(v["backup"]["size"].as_u64().unwrap() > 0);
        assert!(std::path::Path::new(&dir).join("backups").join(&name).exists());
        // Ubah keadaan, lalu restore: penanda kembali, ada backup pengaman.
        { let conn = lock_db(&st); kv_set(&conn, "penanda_v070", "berubah"); }
        let v: Value = c.post(format!("{}/api/backups/restore", base)).header(auth.0, auth.1)
            .json(&json!({"name":name})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "restore: {}", v);
        assert_eq!(v["restart_required"], false);
        let safety = v["safety_backup"].as_str().unwrap().to_string();
        assert!(safety.starts_with("pre-restore-"), "pengaman: {}", safety);
        { let conn = lock_db(&st);
          assert_eq!(kv_get(&conn, "penanda_v070").as_deref(), Some("awal"));
          // Key lokal aktif dipertahankan setelah restore.
          assert_eq!(kv_get(&conn, "local_api_key").as_deref(), Some("sk-test-local")); }
        // Server tetap melayani setelah restore tanpa restart.
        let r = c.get(format!("{}/api/status", base)).header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 200);
        // Path traversal dan nama asing ditolak, tidak menyentuh file lain.
        for jahat in ["../data.sqlite", "..\\data.sqlite", "/etc/passwd", "backup-../../x.sqlite", "data.sqlite"] {
            let r = c.post(format!("{}/api/backups/restore", base)).header(auth.0, auth.1)
                .json(&json!({"name":jahat})).send().await.unwrap();
            assert!(matches!(r.status().as_u16(), 400 | 404), "traversal {} lolos: {}", jahat, r.status());
        }
        let r = c.post(format!("{}/api/backups/restore", base)).header(auth.0, auth.1)
            .json(&json!({"name":"backup-20000101-000000-abc123.sqlite"})).send().await.unwrap();
        assert_eq!(r.status(), 404);
        // File rusak bernama valid ditolak sebelum menukar database.
        let rusak = "backup-20000101-000001-rusak1.sqlite";
        std::fs::write(std::path::Path::new(&dir).join("backups").join(rusak), b"bukan sqlite").unwrap();
        let r = c.post(format!("{}/api/backups/restore", base)).header(auth.0, auth.1)
            .json(&json!({"name":rusak})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        { let conn = lock_db(&st);
          assert_eq!(kv_get(&conn, "penanda_v070").as_deref(), Some("awal")); }
        // Rotasi: buat backup sampai total melebihi 7, daftar tetap maksimal 7.
        for _ in 0..8 {
            let r = c.post(format!("{}/api/backups", base)).header(auth.0, auth.1).send().await.unwrap();
            assert_eq!(r.status(), 200);
        }
        let v: Value = c.get(format!("{}/api/backups", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["keep"], 7);
        let list = v["backups"].as_array().unwrap();
        assert!(list.len() <= 7, "rotasi gagal: {} backup", list.len());
        assert!(list.iter().all(|b| b["name"].is_string() && b["size"].is_number()
            && b["created_at"].is_number()));
    }
    #[tokio::test]
    async fn v070_search_global_dan_move_pool() {
        let (_dir, db) = tmp_dir_db("v070-search");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Custom unik + pool key berlabel unik + combo.
        let v: Value = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"ZebraUnik Provider","prefix":"zebraunik",
                "base_url":"https://api.zebraunik.example/v1","api_key":"sk-rahasia-zebra-123",
                "format":"openai","models":["zebra-model-1"],"headers":{},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        let cid = v["id"].as_i64().unwrap();
        { let conn = lock_db(&st);
          conn.execute("UPDATE pool_keys SET label='Kunci ZebraUnik' WHERE owner=?1",
              params![format!("custom:{}", cid)]).unwrap(); }
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combozebraunik","members":["zebraunik/zebra-model-1"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/search?q=zebraunik", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let results = v["results"].as_array().unwrap();
        let types: Vec<&str> = results.iter().filter_map(|r| r["type"].as_str()).collect();
        for t in ["custom", "model", "combo", "pool_key"] {
            assert!(types.contains(&t), "search tanpa {}: {}", t, v);
        }
        assert!(results.iter().all(|r| r["title"].is_string() && r["subtitle"].is_string()
            && r["tab"].is_string()));
        assert!(results.iter().any(|r| r["type"] == "pool_key" && r["tab"] == "pool"));
        assert!(results.iter().any(|r| r["type"] == "custom" && r["tab"] == "custom"));
        // API key utuh tidak bocor lewat search, dan tidak bisa dicari.
        assert!(!v.to_string().contains("sk-rahasia-zebra-123"), "key bocor di search: {}", v);
        let v: Value = c.get(format!("{}/api/search?q=sk-rahasia-zebra", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(v["results"].as_array().unwrap().iter().all(|r| r["type"] != "pool_key"));
        // Query kosong dan tanpa auth.
        let v: Value = c.get(format!("{}/api/search?q=", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 0);
        let r = c.get(format!("{}/api/search?q=zebraunik", base)).send().await.unwrap();
        assert_eq!(r.status(), 401);
        // Nama lama tidak menghasilkan hasil bawaan.
        let v: Value = c.get(format!("{}/api/search?q=openrouter", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(v["results"].as_array().unwrap().is_empty(), "hasil lama: {}", v);

        // Move: tiga key prioritas sama, urutan awal by id.
        let ids: Vec<i64> = { let conn = lock_db(&st);
            conn.execute("UPDATE pool_keys SET priority=999 WHERE owner=?1", params![format!("custom:{}", cid)]).unwrap();
            for i in 1..=3 {
                conn.execute("INSERT INTO pool_keys(owner,label,api_key,priority) VALUES(?1,?2,?3,0)",
                    params![format!("custom:{}", cid), format!("Move {}", i), format!("sk-move-{}", i)]).unwrap();
            }
            let mut stmt = conn.prepare("SELECT id FROM pool_keys WHERE owner=?1 AND label LIKE 'Move %' ORDER BY priority,id").unwrap();
            stmt.query_map(params![format!("custom:{}", cid)], |r| r.get::<_, i64>(0)).unwrap().filter_map(|r| r.ok()).collect() };
        assert_eq!(ids.len(), 3);
        // Key ketiga naik dua kali jadi pertama walau prioritas awal sama.
        for _ in 0..2 {
            let v: Value = c.post(format!("{}/api/pool/keys/{}/move", base, ids[2]))
                .header(auth.0, auth.1).json(&json!({"direction":"up"}))
                .send().await.unwrap().json().await.unwrap();
            assert_eq!(v["ok"], true); assert_eq!(v["moved"], true);
        }
        let v: Value = c.post(format!("{}/api/pool/keys/{}/move", base, ids[2]))
            .header(auth.0, auth.1).json(&json!({"direction":"up"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["moved"], false, "di tepi atas harus moved:false");
        assert_eq!(v["order"][0], ids[2]);
        // Turun sekali, lalu cek urutan tersimpan di DB.
        let v: Value = c.post(format!("{}/api/pool/keys/{}/move", base, ids[2]))
            .header(auth.0, auth.1).json(&json!({"direction":"down"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["moved"], true);
        assert_eq!(&v["order"].as_array().unwrap()[..3], json!([ids[0], ids[2], ids[1]]).as_array().unwrap().as_slice());
        { let conn = lock_db(&st);
          let mut stmt = conn.prepare("SELECT id FROM pool_keys WHERE owner=?1 AND label LIKE 'Move %' ORDER BY priority,id").unwrap();
          let order: Vec<i64> = stmt.query_map(params![format!("custom:{}", cid)], |r| r.get::<_, i64>(0)).unwrap()
              .filter_map(|r| r.ok()).collect();
          assert_eq!(order, vec![ids[0], ids[2], ids[1]]); }
        // Arah salah dan id tidak ada.
        let r = c.post(format!("{}/api/pool/keys/{}/move", base, ids[0]))
            .header(auth.0, auth.1).json(&json!({"direction":"kiri"})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        let r = c.post(format!("{}/api/pool/keys/999999/move", base))
            .header(auth.0, auth.1).json(&json!({"direction":"up"})).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }
    #[tokio::test]
    async fn v070_status_alerts_dan_enkripsi_jujur() {
        let (_dir, db) = tmp_dir_db("v070-status");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let (owner1, owner2) = { let conn = lock_db(&st);
          let mk = |name:&str,prefix:&str| { conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES(?1,?2,'https://api.contoh.com/v1','','openai','[\"m1\"]','{}',1)", params![name,prefix]).unwrap(); format!("custom:{}", conn.last_insert_rowid()) };
          let o1 = mk("TipisSatu","tipis1"); let o2 = mk("TipisDua","tipis2");
          conn.execute("INSERT INTO pool_keys(owner,label,api_key) VALUES(?1,'OR Tipis','sk-tipis')", params![o1]).unwrap();
          let kid = conn.last_insert_rowid();
          conn.execute("INSERT INTO quota_cache(owner,key_id,label,available,source,limit_val,used_val,remaining_val,unit,checked_at,note)
              VALUES(?1,?2,'OR Tipis',1,'tes',10.0,10.0,0.0,'USD',?3,'')",
              params![o1, kid, now_secs()]).unwrap();
          conn.execute("INSERT INTO pool_keys(owner,label,api_key) VALUES(?1,'DS Tipis','sk-ds')", params![o2]).unwrap();
          let kid2 = conn.last_insert_rowid();
          conn.execute("INSERT INTO quota_cache(owner,key_id,label,available,source,limit_val,used_val,remaining_val,unit,checked_at,note)
              VALUES(?1,?2,'DS Tipis',1,'tes',100.0,95.0,5.0,'USD',?3,'')",
              params![o2, kid2, now_secs()]).unwrap(); (o1,o2) };
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["version"], VERSION);
        assert!(v["pool_thin"].as_array().unwrap().iter().any(|g| g["owner"] == owner1),
            "pool_thin: {}", v);
        let qw = v["quota_warnings"].as_array().unwrap();
        assert!(qw.iter().any(|q| q["owner"] == owner1 && q["level"] == "empty"), "quota: {}", v);
        assert!(qw.iter().any(|q| q["owner"] == owner2 && q["level"] == "low"), "quota: {}", v);
        let alerts = v["alerts"].as_array().unwrap();
        assert!(alerts.iter().any(|a| a["type"] == "quota_empty" && a["level"] == "critical"
            && a["tab"] == "quota"), "alerts: {}", v);
        assert!(alerts.iter().any(|a| a["type"] == "pool_thin" && a["tab"] == "pool"), "alerts: {}", v);
        assert!(v.get("pin").is_none(), "pin harus hilang dari status: {}", v);
        assert_eq!(v["migration_needed"], false);
        assert_eq!(v["encryption_locked"], false);
        assert_eq!(v["backups"]["keep"], 7);
        assert_eq!(v["encryption"]["enabled"], false);
        let v: Value = c.get(format!("{}/api/encryption/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["enabled"], false);
        assert_eq!(v["migration_needed"], false);
        assert_eq!(v["encryption_locked"], false);
    }


    #[tokio::test]
    async fn v080_alert_dismiss_reset() {
        let (_dir, db) = tmp_dir_db("v080-alert");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('AlertKu','alertku','https://api.contoh.com/v1','','openai','[\"m1\"]','{}',1)", []).unwrap();
          let owner = format!("custom:{}", conn.last_insert_rowid());
          conn.execute("INSERT INTO pool_keys(owner,label,api_key,cooldown_until) VALUES(?1,'OR','sk-x',?2)",
              params![owner, now_secs() + 3600]).unwrap(); }
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let alert = v["alerts"].as_array().unwrap().iter()
            .find(|a| a["type"] == "pool_thin").cloned().expect("alert pool_thin ada");
        let r = c.post(format!("{}/api/alerts/dismiss", base)).header(auth.0, auth.1)
            .json(&json!({"id": alert["id"], "fingerprint": alert["fingerprint"], "level": alert["level"]}))
            .send().await.unwrap();
        assert!(r.status().is_success());
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(!v["alerts"].as_array().unwrap().iter().any(|a| a["id"] == alert["id"]),
            "alert ditutup tidak muncul lagi: {}", v);
        let r = c.post(format!("{}/api/alerts/reset", base)).header(auth.0, auth.1)
            .json(&json!({})).send().await.unwrap();
        assert!(r.status().is_success());
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(v["alerts"].as_array().unwrap().iter().any(|a| a["id"] == alert["id"]),
            "reset menampilkan lagi: {}", v);
    }
    #[test]
    fn v080_enkripsi_unit() {
        let salt = urandom_bytes(16);
        let key = derive_master("password-benar", &salt).unwrap();
        let wrong = derive_master("password-salah", &salt).unwrap();
        let ct = encrypt_with(&key, "sk-rahasia");
        assert!(ct.starts_with("enc:v1:") && !ct.contains("sk-rahasia"));
        assert_eq!(decrypt_with(&key, &ct).as_deref(), Some("sk-rahasia"));
        assert!(decrypt_with(&wrong, &ct).is_none(), "kunci salah harus gagal");
        let ct2 = encrypt_with(&key, "sk-rahasia");
        assert_ne!(ct, ct2, "nonce acak per nilai");
    }
    #[tokio::test]
    async fn v080_endpoint_sisa() {
        let (_dir, db) = tmp_dir_db("v080-endpoint");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.post(format!("{}/v1/messages/count_tokens", base)).header(auth.0, auth.1)
            .json(&json!({"model": "cc/claude-sonnet-5", "messages": [{"role": "user", "content": "halo dunia"}]}))
            .send().await.unwrap().json().await.unwrap();
        assert!(v["input_tokens"].as_i64().unwrap() > 0, "count_tokens: {}", v);
        // Web fetch SSRF ditolak.
        let r = c.post(format!("{}/v1/web/fetch", base)).header(auth.0, auth.1)
            .json(&json!({"url": "http://127.0.0.1:20128/api/status"})).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 400);
        let r = c.post(format!("{}/v1/web/fetch", base)).header(auth.0, auth.1)
            .json(&json!({"url": "http://10.0.0.5/admin"})).send().await.unwrap();
        assert_eq!(r.status().as_u16(), 400);
        // MCP dasar.
        let v: Value = c.post(format!("{}/mcp", base)).header(auth.0, auth.1)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send().await.unwrap().json().await.unwrap();
        assert!(v.to_string().contains("list_models"), "mcp: {}", v);
    }
    #[tokio::test]
    async fn v010_pool_bulk_action_test_disable_delete() {
        // Mock upstream daftar model untuk aksi test massal.
        let upstream = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"mock-1"}]})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let (_dir, db) = tmp_dir_db("v010-bulk");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Dua custom provider: A punya 3 key, B punya 1 key.
        let mut owners = Vec::new();
        for (name, prefix) in [("BulkA", "bulka010"), ("BulkB", "bulkb010")] {
            let v: Value = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
                .json(&json!({"name":name,"prefix":prefix,"base_url":up,"api_key":"",
                    "format":"openai","models":["mock-1"],"headers":{},"enabled":true}))
                .send().await.unwrap().json().await.unwrap();
            owners.push(format!("custom:{}", v["id"].as_i64().unwrap()));
        }
        let (owner_a, owner_b) = (owners[0].clone(), owners[1].clone());
        let ids_a: Vec<i64> = {
            let conn = lock_db(&st);
            let mut out = Vec::new();
            for i in 1..=3 {
                conn.execute("INSERT INTO pool_keys(owner,label,api_key) VALUES(?1,?2,?3)",
                    params![owner_a, format!("A{}", i), format!("sk-a{}", i)]).unwrap();
                out.push(conn.last_insert_rowid());
            }
            out
        };
        let id_b: i64 = {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO pool_keys(owner,label,api_key) VALUES(?1,'B1','sk-b1')",
                params![owner_b]).unwrap();
            conn.last_insert_rowid()
        };
        let bulk = |body: Value| {
            let (c, base) = (c.clone(), base.clone());
            async move {
                let r = c.post(format!("{}/api/pool/bulk", base))
                    .header("Authorization", concat!("Bearer ", "sk-test-local"))
                    .json(&body).send().await.unwrap();
                let status = r.status().as_u16();
                (status, r.json::<Value>().await.unwrap_or(json!({})))
            }
        };
        // Tanpa auth ditolak; validasi action/ids/owner.
        let r = c.post(format!("{}/api/pool/bulk", base))
            .json(&json!({"owner":owner_a,"action":"delete","ids":[ids_a[0]]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 401);
        for body in [
            json!({"owner":owner_a,"action":"ledakkan","ids":[ids_a[0]]}),
            json!({"owner":owner_a,"action":"delete","ids":[]}),
            json!({"action":"delete","ids":[ids_a[0]]}),
            json!({"owner":"  ","action":"delete","ids":[ids_a[0]]}),
        ] {
            let (status, _) = bulk(body).await;
            assert_eq!(status, 400);
        }
        // Test massal: milik A ok, milik B dan id asing gagal per key,
        // urutan laporan sama dengan urutan ids.
        let (status, v) = bulk(json!({"owner":owner_a,"action":"test",
            "ids":[ids_a[0], id_b, 999999]})).await;
        assert_eq!(status, 200, "bulk test: {}", v);
        assert_eq!(v["succeeded"], 1); assert_eq!(v["failed"], 2);
        let res = v["results"].as_array().unwrap();
        assert_eq!(res[0]["id"], ids_a[0]); assert_eq!(res[0]["ok"], true);
        assert_eq!(res[0]["label"], "A1");
        assert_eq!(res[1]["id"], id_b); assert_eq!(res[1]["ok"], false);
        assert_eq!(res[1]["label"], "B1");
        assert!(res[1]["error"].as_str().unwrap().contains("bukan milik"));
        assert_eq!(res[2]["ok"], false);
        assert!(res[2]["error"].as_str().unwrap().contains("tidak ditemukan"));
        // Disable massal lewat alias provider: A1+A2 mati, B tetap hidup.
        let (status, v) = bulk(json!({"provider":owner_a,"action":"disable",
            "ids":[ids_a[0], ids_a[1], id_b]})).await;
        assert_eq!(status, 200, "bulk disable: {}", v);
        assert_eq!(v["succeeded"], 2); assert_eq!(v["failed"], 1);
        {
            let conn = lock_db(&st);
            let enabled = |id: i64| conn.query_row(
                "SELECT enabled FROM pool_keys WHERE id=?1", params![id],
                |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(enabled(ids_a[0]), 0);
            assert_eq!(enabled(ids_a[1]), 0);
            assert_eq!(enabled(ids_a[2]), 1);
            assert_eq!(enabled(id_b), 1, "key provider lain ikut nonaktif");
        }
        // Delete massal: A2 hilang, B tidak tersentuh.
        let (status, v) = bulk(json!({"owner":owner_a,"action":"delete",
            "ids":[ids_a[1], id_b]})).await;
        assert_eq!(status, 200, "bulk delete: {}", v);
        assert_eq!(v["succeeded"], 1); assert_eq!(v["failed"], 1);
        {
            let conn = lock_db(&st);
            let count = |id: i64| conn.query_row(
                "SELECT COUNT(*) FROM pool_keys WHERE id=?1", params![id],
                |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(count(ids_a[1]), 0);
            assert_eq!(count(id_b), 1, "key provider lain ikut terhapus");
        }
        // ids duplikat didedupe: satu laporan, bukan gagal kedua.
        let (status, v) = bulk(json!({"owner":owner_a,"action":"disable",
            "ids":[ids_a[2], ids_a[2], ids_a[2]]})).await;
        assert_eq!(status, 200, "bulk duplikat: {}", v);
        assert_eq!(v["total"], 1); assert_eq!(v["succeeded"], 1);
        // ids raksasa ditolak sebelum menyentuh apa pun.
        let giant: Vec<i64> = (0..501).map(|i| 900000 + i).collect();
        let (status, _) = bulk(json!({"owner":owner_a,"action":"delete","ids":giant})).await;
        assert_eq!(status, 400, "501 ids harus ditolak");
        // Owner bukan custom ditolak.
        let r = c.put(format!("{}/api/pool/perplexity-web/settings", base))
            .header(auth.0, auth.1)
            .json(&json!({"strategy":"round_robin","sticky":2})).send().await.unwrap();
        assert_eq!(r.status(), 404, "settings owner lama harus 404");
        let r = c.put(format!("{}/api/pool/provider-ngawur-010/settings", base))
            .header(auth.0, auth.1)
            .json(&json!({"strategy":"round_robin","sticky":2})).send().await.unwrap();
        assert_eq!(r.status(), 404);
    }

    #[tokio::test]
    async fn v010_migrasi_dekripsi_permanen_dan_cleanup_oauth_pin() {
        let (dir, db) = tmp_dir_db("v010-migrasi");
        // Bangun database lama: schema baru dulu, lalu isi keadaan lama
        // (pin_hash, oauth_tokens, nilai enc:v1:) secara manual.
        let st0 = test_state(&db);
        let salt = urandom_bytes(16);
        let key = derive_master("password-lama-benar", &salt).unwrap();
        let (id_or, id_gh, id_kim_oauth, id_kim_api);
        {
            let conn = lock_db(&st0);
            kv_set(&conn, "pin_hash", "v1$60000$abcd$ef01");
            conn.execute_batch(
                "CREATE TABLE oauth_tokens(id INTEGER PRIMARY KEY AUTOINCREMENT, provider TEXT, label TEXT, access_token TEXT, refresh_token TEXT, expires_at INTEGER DEFAULT 0, extra TEXT DEFAULT '{}', created_at INTEGER DEFAULT 0, pool_key_id INTEGER DEFAULT 0);")
                .unwrap();
            let insert = |owner: &str, label: &str, plain: &str| -> i64 {
                conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES(?1,?2,?3,1)",
                    params![owner, label, encrypt_with(&key, plain)]).unwrap();
                conn.last_insert_rowid()
            };
            id_or = insert("openrouter", "OR 1", "sk-openrouter-plain");
            id_gh = insert("github", "OAuth 5", "token-copilot-lama");
            id_kim_oauth = insert("kimchi", "OAuth 7", "token-kimchi-oauth");
            id_kim_api = insert("kimchi", "Kimchi 1", "sk-kimchi-api-plain");
            conn.execute("INSERT INTO oauth_tokens(provider,access_token,refresh_token,extra,pool_key_id) VALUES('github',?1,?2,?3,?4)",
                params![encrypt_with(&key, "token-copilot-lama"),
                        encrypt_with(&key, "refresh-lama"),
                        encrypt_with(&key, "{}"), id_gh]).unwrap();
            conn.execute("INSERT INTO oauth_tokens(provider,access_token,refresh_token,extra,pool_key_id) VALUES('kimchi',?1,'','{}',?2)",
                params![encrypt_with(&key, "token-kimchi-oauth"), id_kim_oauth]).unwrap();
            conn.execute("INSERT INTO gateway_keys(name,api_key,enabled) VALUES('gw',?1,1)",
                params![encrypt_with(&key, "sk-gw-plain")]).unwrap();
            conn.execute("INSERT INTO cookies(provider_id,cookie) VALUES('perplexity-web',?1)",
                params![encrypt_with(&key, "cookie-plain")]).unwrap();
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Ku','ku010','https://api.contoh.com/v1','','openai','[\"m1\"]',?1,1)",
                params![encrypt_with(&key, "{\"X-Api-Key\":\"header-plain\"}")]).unwrap();
            kv_set(&conn, "encryption_salt", &b64_encode(&salt));
            kv_set(&conn, "encryption_verifier", &encrypt_with(&key, "neko-verify-v1"));
            conn.execute("DELETE FROM kv WHERE k IN ('legacy_builtin_migrated_v012','v010_cleanup_done','cleanup_v010_done')", []).unwrap();
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
        }
        drop(st0);
        // Start versi baru: cleanup PIN/OAuth jalan, enkripsi masih terkunci.
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        {
            let conn = lock_db(&st);
            assert!(kv_get(&conn, "pin_hash").is_none(), "pin_hash harus dibersihkan");
            let oauth_table: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(oauth_table, 0, "oauth_tokens harus dibuang");
            let enabled = |id: i64| conn.query_row(
                "SELECT enabled FROM pool_keys WHERE id=?1", params![id],
                |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(enabled(id_or), 0, "key lama harus diarsip nonaktif");
            assert_eq!(enabled(id_gh), 0, "key OAuth-only harus nonaktif");
            assert_eq!(enabled(id_kim_oauth), 0, "key lama harus nonaktif");
            assert_eq!(enabled(id_kim_api), 0, "key lama diarsip nonaktif, tidak dihapus");
            let owners: Vec<String> = conn.prepare("SELECT DISTINCT owner FROM pool_keys").unwrap()
                .query_map([], |r| r.get(0)).unwrap().filter_map(|r| r.ok()).collect();
            assert!(owners.iter().all(|o| o.starts_with("custom:")), "owner lama tersisa: {:?}", owners);
            // Nilai masih ciphertext sebelum migrasi.
            let raw: String = conn.query_row(
                "SELECT api_key FROM pool_keys WHERE id=?1", params![id_or],
                |r| r.get(0)).unwrap();
            assert!(raw.starts_with("enc:v1:"), "sebelum migrasi harus ciphertext: {}", raw);
        }
        // Status memberi tahu UI: migration_needed + encryption_locked.
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["migration_needed"], true, "status: {}", v);
        assert_eq!(v["encryption_locked"], true);
        assert_eq!(v["encryption"]["migration_needed"], true);
        let v: Value = c.get(format!("{}/api/encryption/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["migration_needed"], true);
        assert_eq!(v["encryption_locked"], true);
        // Chat tetap 423 selama belum didekripsi.
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"oc/model-a","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status().as_u16(), 423);
        // Transcription multipart dan tes custom juga 423, bukan bypass
        // mengirim key kosong ke upstream.
        let r = c.post(format!("{}/v1/audio/transcriptions", base)).header(auth.0, auth.1)
            .header("content-type", "multipart/form-data; boundary=----tes010")
            .body("------tes010\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\noc/model-a\r\n------tes010--\r\n")
            .send().await.unwrap();
        assert_eq!(r.status().as_u16(), 423, "transcription bypass locked");
        let r = c.post(format!("{}/api/custom-providers/test", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":"https://api.contoh.com/v1","api_key":"","format":"openai"}))
            .send().await.unwrap();
        assert_eq!(r.status().as_u16(), 423, "tes custom bypass locked");
        // Password salah: 403 (bukan 401, supaya dashboard tidak
        // menghapus API key lokal dan memaksa login ulang), tanpa
        // merusak apa pun, dan sesi lokal tetap sah sesudahnya.
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"password-salah"})).send().await.unwrap();
        assert_eq!(r.status(), 403, "password migrasi salah tidak boleh 401");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["code"], "migration_password_wrong");
        assert_eq!(v["migration_needed"], true);
        let r = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "sesi lokal terkunci sesudah password migrasi salah");
        {
            let conn = lock_db(&st);
            assert!(kv_get(&conn, "encryption_salt").is_some(), "salt hilang sesudah password salah");
            let raw: String = conn.query_row(
                "SELECT api_key FROM pool_keys WHERE id=?1", params![id_or],
                |r| r.get(0)).unwrap();
            assert!(raw.starts_with("enc:v1:"), "password salah merusak data: {}", raw);
        }
        // Password benar: dekripsi permanen, backup dibuat dulu.
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"password-lama-benar"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["ok"], true, "migrasi: {}", v);
        assert_eq!(v["migration_needed"], false);
        assert!(v["decrypted"].as_u64().unwrap() >= 7, "semua nilai terdekripsi: {}", v);
        let backup_name = v["backup"].as_str().unwrap().to_string();
        assert!(backup_name.starts_with("pre-migrate-decrypt"), "backup: {}", backup_name);
        assert!(std::path::Path::new(&dir).join("backups").join(&backup_name).exists());
        {
            let conn = lock_db(&st);
            let plain = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, String>(0)).unwrap();
            assert_eq!(plain(&format!("SELECT api_key FROM pool_keys WHERE id={}", id_or)),
                "sk-openrouter-plain");
            assert_eq!(plain(&format!("SELECT api_key FROM pool_keys WHERE id={}", id_kim_api)),
                "sk-kimchi-api-plain");
            assert_eq!(plain("SELECT api_key FROM gateway_keys LIMIT 1"), "sk-gw-plain");
            assert_eq!(plain("SELECT api_key FROM pool_keys WHERE label='cookie lama'"),
                "cookie-plain");
            assert_eq!(plain("SELECT headers FROM custom_providers LIMIT 1"),
                "{\"X-Api-Key\":\"header-plain\"}");
            assert!(kv_get(&conn, "encryption_salt").is_none());
            assert!(kv_get(&conn, "encryption_verifier").is_none());
            assert!(kv_get(&conn, "encryption_mode").is_none());
            assert!(!migration_needed_db(&conn));
        }
        // Endpoint tidak aktif lagi sesudah migrasi; status bersih.
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"password-lama-benar"})).send().await.unwrap();
        assert_eq!(r.status(), 409);
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["migration_needed"], false);
        // Key baru ke owner lama ditolak; ke custom arsip diterima plaintext.
        let r = c.post(format!("{}/api/pool/openrouter/keys", base)).header(auth.0, auth.1)
            .json(&json!({"api_key":"sk-baru-plain"})).send().await.unwrap();
        assert_eq!(r.status(), 404);
        let archived_owner: String = { let conn = lock_db(&st);
            conn.query_row("SELECT owner FROM pool_keys WHERE id=?1", params![id_or], |r| r.get(0)).unwrap() };
        let r = c.post(format!("{}/api/pool/{}/keys", base, archived_owner)).header(auth.0, auth.1)
            .json(&json!({"api_key":"sk-baru-plain"})).send().await.unwrap();
        assert_eq!(r.status(), 200);
        {
            let conn = lock_db(&st);
            let raw: String = conn.query_row(
                "SELECT api_key FROM pool_keys WHERE owner=?1 ORDER BY id DESC LIMIT 1",
                params![archived_owner], |r| r.get(0)).unwrap();
            assert_eq!(raw, "sk-baru-plain");
        }
        let v: Value = c.get(format!("{}/api/pool/keys/{}/reveal", base, id_or))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["api_key"], "sk-openrouter-plain");
    }

    #[tokio::test]
    async fn v010_endpoint_terhapus_404_dan_settings_default() {
        let (_dir, db) = tmp_dir_db("v010-404");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Semua endpoint fitur terhapus harus 404, bukan diam-diam jalan.
        for path in ["/api/pin/status", "/api/oauth/providers", "/api/export",
                     "/api/headroom", "/api/headroom/status"] {
            let r = c.get(format!("{}{}", base, path)).header(auth.0, auth.1)
                .send().await.unwrap();
            assert_eq!(r.status(), 404, "GET {} harus 404", path);
        }
        for path in ["/api/pin/set", "/api/pin/verify", "/api/pin/disable",
                     "/api/oauth/github/start", "/api/oauth/github/finish",
                     "/api/oauth/github/disconnect", "/api/import",
                     "/api/encryption/enable", "/api/encryption/unlock",
                     "/api/encryption/lock", "/api/encryption/rotate",
                     "/api/encryption/disable"] {
            let r = c.post(format!("{}{}", base, path)).header(auth.0, auth.1)
                .json(&json!({"password":"x","pin":"1234"})).send().await.unwrap();
            assert_eq!(r.status(), 404, "POST {} harus 404", path);
        }
        // Metode lain pada endpoint yatim juga 404, bukan 405/hidup lagi.
        for path in ["/api/encryption/enable", "/api/encryption/unlock",
                     "/api/pin/status", "/api/oauth/providers", "/api/export",
                     "/api/import", "/api/headroom/status"] {
            let r = c.delete(format!("{}{}", base, path)).header(auth.0, auth.1)
                .send().await.unwrap();
            assert_eq!(r.status(), 404, "DELETE {} harus 404", path);
            let r = c.put(format!("{}{}", base, path)).header(auth.0, auth.1)
                .json(&json!({"enabled":true})).send().await.unwrap();
            assert_eq!(r.status(), 404, "PUT {} harus 404", path);
        }
        // Default settings: rtk nyala, caveman mati, ponytail nyala, pxpipe nyala.
        let v: Value = c.get(format!("{}/api/settings", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["rtk_enabled"], true, "settings: {}", v);
        assert_eq!(v["caveman_enabled"], false);
        assert_eq!(v["ponytail_enabled"], true);
        assert_eq!(v["pxpipe_enabled"], true);
        assert!(v.get("headroom_enabled").is_none() && v.get("round_robin").is_none());
        // Settings lama dengan field terhapus tetap ter-parse (unit).
        let old: Settings = serde_json::from_str(
            "{\"rtk_enabled\":true,\"caveman_enabled\":false,\"ponytail_enabled\":false,\
              \"round_robin\":true,\"headroom_enabled\":true,\
              \"headroom_url\":\"http://127.0.0.1:9999\",\"pxpipe_enabled\":true}")
            .expect("settings lama harus ter-parse");
        assert!(!old.ponytail_enabled, "pilihan lama user dihormati");
        // Endpoint lama 404.
        for path in ["/api/providers", "/api/provider-config/azure"] {
            let r = c.get(format!("{}{}", base, path)).header(auth.0, auth.1).send().await.unwrap();
            assert_eq!(r.status(), 404, "GET {} harus 404", path);
        }
        // Combo member bukan custom ditolak; member custom diterima.
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combocek010","members":["oc/big-pickle"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400);
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"Cek","prefix":"cek010","base_url":"https://api.contoh.com/v1","api_key":"sk-1","format":"openai","models":["big-pickle"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combocek010","members":["cek010/big-pickle"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/search?q=combocek010", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let combo = v["results"].as_array().unwrap().iter()
            .find(|r| r["type"] == "combo").expect("combo ketemu di search");
        assert!(!combo["subtitle"].as_str().unwrap().to_lowercase().contains("member"),
            "subtitle search: {}", combo);
    }

    #[tokio::test]
    async fn v010_review_tinggi_singleflight_rate_deadline() {
        // Single-flight: percobaan kedua ditolak selagi pertama jalan,
        // sesudah guard dilepas boleh lagi.
        let flag = std::sync::atomic::AtomicBool::new(false);
        let g1 = try_acquire_flag(&flag).expect("pertama harus dapat");
        assert!(try_acquire_flag(&flag).is_none(), "kedua harus ditolak");
        drop(g1);
        assert!(try_acquire_flag(&flag).is_some(), "sesudah selesai boleh lagi");
        // Panel migrasi UI tidak boleh memicu logout generik 401.
        assert!(dashboard_html().contains(
            "api(\"/api/migrate-decrypt\", { method: \"POST\", body: { password: pw }, skipAuthRedirect: true, timeoutMs: 180000 })"),
            "panel migrasi harus skipAuthRedirect");
        // Rate limit migrasi: 429 membawa retry_after, lalu pulih
        // sendiri sesudah jendela 60 detik (tidak terkunci permanen).
        let (_dir, db) = tmp_dir_db("v010-review-rate");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let bucket = auth_bucket("migrate-decrypt");
        { let mut map = lock(&st.auth_fail);
          map.insert(bucket.clone(), (now_secs(), 30)); }
        assert!(auth_retry_after(&st, "migrate-decrypt") > 0);
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"apa-saja"})).send().await.unwrap();
        assert_eq!(r.status(), 429);
        assert!(r.headers().contains_key("retry-after"));
        let v: Value = r.json().await.unwrap();
        assert!(v["retry_after_secs"].as_i64().unwrap() >= 1, "429: {}", v);
        // Jendela lewat: percobaan berikutnya jalan lagi (409 karena
        // database ini tidak terenkripsi, bukan 429 selamanya).
        { let mut map = lock(&st.auth_fail);
          map.insert(bucket, (now_secs() - 61, 30)); }
        assert_eq!(auth_retry_after(&st, "migrate-decrypt"), 0);
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"apa-saja"})).send().await.unwrap();
        assert_eq!(r.status(), 409, "rate limit tidak pulih");
        // Password raksasa ditolak sebelum Argon2.
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"x".repeat(2048)})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        // Deadline tes massal: upstream lambat 3 detik, anggaran
        // 150ms harus kembali cepat dengan laporan timeout per key
        // dan tanpa health yang ditulis sesudahnya.
        let upstream = Router::new().route("/v1/models", get(|| async {
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            Json(json!({"data":[{"id":"mock-1"}]}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let cid = { let conn = lock_db(&st);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Lambat','lambat010',?1,'','openai','[\"mock-1\"]','{}',1)",
                params![up]).unwrap();
            conn.last_insert_rowid() };
        let mut keys = Vec::new();
        for i in 1..=2 {
            let mut k = dummy_pool_key(&format!("custom:{}", cid),
                &format!("Lambat {}", i), format!("sk-lambat-{}", i));
            k.id = 9100 + i;
            keys.push(k);
        }
        let started = Instant::now();
        let results = test_pool_keys_deadline(&st, keys,
            std::time::Duration::from_millis(150)).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(2),
            "deadline tes massal tidak ditegakkan: {:?}", started.elapsed());
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(|r| r["ok"] == false
            && r["error"].as_str().unwrap_or("").contains("timeout")),
            "hasil deadline: {:?}", results);
        { let conn = lock_db(&st);
          let n: i64 = conn.query_row("SELECT COUNT(*) FROM health_results",
              [], |r| r.get(0)).unwrap();
          assert_eq!(n, 0, "health ditulis sesudah deadline"); }
        // Token OAuth lama tidak pernah dites/dikirim lagi.
        let mut oauth_key = dummy_pool_key("github", "OAuth 5", "token-lama".into());
        oauth_key.id = 9201;
        let v = test_pool_key(&st, &oauth_key).await;
        assert_eq!(v["ok"], false);
        assert_eq!(v["testable"], false, "token OAuth ikut dites: {}", v);
        assert!(v["error"].as_str().unwrap().contains("tidak ditemukan"));
    }


    #[tokio::test]
    async fn v011_cleanup_backup_pengaman_dan_tunda_saat_gagal() {
        let (dir, db) = tmp_dir_db("v011-cleanup");
        let backups = std::path::Path::new(&dir).join("backups");
        let pre_count = |backups: &std::path::Path| -> usize {
            std::fs::read_dir(backups).map(|rd| rd.filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy()
                    .starts_with("pre-v010-cleanup-")).count()).unwrap_or(0)
        };
        // Start bersih: tidak ada yang dibersihkan, tidak ada backup.
        let st0 = test_state(&db);
        assert_eq!(pre_count(&backups), 0, "backup dibuat tanpa cleanup");
        // Keadaan lama: PIN, OAuth, legacy provider_keys, api_key custom.
        {
            let conn = lock_db(&st0);
            kv_set(&conn, "pin_hash", "v1$lama");
            conn.execute_batch(
                "CREATE TABLE oauth_tokens(id INTEGER PRIMARY KEY, provider TEXT, access_token TEXT, pool_key_id INTEGER DEFAULT 0);
                 INSERT INTO oauth_tokens(provider,access_token) VALUES('github','token-lama');")
                .unwrap();
            conn.execute("INSERT INTO provider_keys(provider_id,api_key) VALUES('openrouter','sk-legacy')", []).unwrap();
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Ku','ku011','https://api.contoh.com/v1','sk-custom-legacy','openai','[]','{}',1)", []).unwrap();
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('github','OAuth 1','token-lama',1)", []).unwrap();
        }
        drop(st0);
        // Start berikutnya: backup pengaman dulu, baru cleanup jalan.
        let st = test_state(&db);
        assert_eq!(pre_count(&backups), 1, "backup pre-cleanup harus tepat satu");
        let backup_file = std::fs::read_dir(&backups).unwrap()
            .filter_map(|e| e.ok()).map(|e| e.path())
            .find(|p| p.file_name().unwrap().to_string_lossy()
                .starts_with("pre-v010-cleanup-")).unwrap();
        {
            let conn = lock_db(&st);
            assert!(kv_get(&conn, "pin_hash").is_none(), "pin belum dibersihkan");
            let oauth: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(oauth, 0, "oauth_tokens belum dibuang");
            let legacy: i64 = conn.query_row("SELECT COUNT(*) FROM provider_keys", [], |r| r.get(0)).unwrap();
            assert_eq!(legacy, 0);
            let custom_key: String = conn.query_row(
                "SELECT api_key FROM custom_providers LIMIT 1", [], |r| r.get(0)).unwrap();
            assert_eq!(custom_key, "");
        }
        // Isi backup adalah keadaan SEBELUM cleanup.
        {
            let bak = Connection::open_with_flags(&backup_file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(kv_get(&bak, "pin_hash").as_deref(), Some("v1$lama"),
                "backup tidak berisi keadaan sebelum cleanup");
            let oauth: i64 = bak.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(oauth, 1, "backup kehilangan oauth_tokens");
        }
        // Cleanup berikutnya tidak membuat backup berulang.
        { let conn = lock_db(&st); kv_set(&conn, "pin_hash", "v1$lagi"); }
        drop(st);
        let st = test_state(&db);
        assert_eq!(pre_count(&backups), 1, "backup pre-cleanup dibuat berulang");
        assert!(kv_get(&lock_db(&st), "pin_hash").is_none());
        drop(st);

        // Backup gagal: cleanup destruktif ditunda, data lama utuh.
        let (dir2, db2) = tmp_dir_db("v011-cleanup-gagal");
        let st = test_state(&db2);
        {
            let conn = lock_db(&st);
            kv_set(&conn, "pin_hash", "v1$jangan-hilang");
            conn.execute_batch(
                "CREATE TABLE oauth_tokens(id INTEGER PRIMARY KEY, provider TEXT, access_token TEXT, pool_key_id INTEGER DEFAULT 0);")
                .unwrap();
        }
        drop(st);
        // Folder backups terhalang file biasa: backup pasti gagal.
        std::fs::write(std::path::Path::new(&dir2).join("backups"), "penghalang").unwrap();
        {
            let conn = init_db(&db2);
            assert_eq!(kv_get(&conn, "pin_hash").as_deref(), Some("v1$jangan-hilang"),
                "cleanup jalan padahal backup gagal");
            let oauth: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='oauth_tokens'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(oauth, 1, "oauth_tokens di-drop padahal backup gagal");
        }
        // Penghalang dibuang: start berikutnya backup + cleanup jalan.
        std::fs::remove_file(std::path::Path::new(&dir2).join("backups")).unwrap();
        {
            let conn = init_db(&db2);
            assert!(kv_get(&conn, "pin_hash").is_none(), "cleanup tidak jalan sesudah backup bisa");
        }
        assert_eq!(pre_count(&std::path::Path::new(&dir2).join("backups")), 1);
    }

    #[tokio::test]
    async fn v011_guard_terkunci_config_merge_dan_migrasi_parsial() {
        let (_dir, db) = tmp_dir_db("v011-guard");
        let st = test_state(&db);
        let (pool_id, gw_id, custom_id) = {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('PoolKu','poolku011','https://api.contoh.com/v1','','openai','[]','{}',1)", []).unwrap();
            let pool_owner = format!("custom:{}", conn.last_insert_rowid());
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES(?1,'OR 1','sk-plain-011',1)", params![pool_owner]).unwrap();
            let pool_id = conn.last_insert_rowid();
            conn.execute("INSERT INTO gateway_keys(name,api_key,enabled) VALUES('gw','sk-gw-011',1)", []).unwrap();
            let gw_id = conn.last_insert_rowid();
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Ku','ku011g','https://api.contoh.com/v1','','openai','[]','{}',1)", []).unwrap();
            (pool_id, gw_id, conn.last_insert_rowid())
        };
        // Database lama terenkripsi utuh: semua tulis destruktif 423.
        let salt = urandom_bytes(16);
        let key = derive_master("password-011", &salt).unwrap();
        {
            let conn = lock_db(&st);
            kv_set(&conn, "encryption_salt", &b64_encode(&salt));
            kv_set(&conn, "encryption_verifier", &encrypt_with(&key, "neko-verify-v1"));
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
        }
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let locked = [
            ("PUT", format!("{}/api/pool/keys/{}", base, pool_id), json!({"enabled":false})),
            ("DELETE", format!("{}/api/pool/keys/{}", base, pool_id), json!({})),
            ("POST", format!("{}/api/pool/keys/{}/wake", base, pool_id), json!({})),
            ("DELETE", format!("{}/api/custom-providers/{}", base, custom_id), json!({})),
            ("PUT", format!("{}/api/gateway-keys/{}", base, gw_id),
                json!({"name":"gw","enabled":true})),
            ("DELETE", format!("{}/api/gateway-keys/{}", base, gw_id), json!({})),
            ("POST", format!("{}/api/gateway-keys/{}/pause", base, gw_id),
                json!({"enabled":false})),
        ];
        for (method, url, body) in locked {
            let req = match method {
                "PUT" => c.put(&url), "DELETE" => c.delete(&url), _ => c.post(&url),
            };
            let r = req.header(auth.0, auth.1).json(&body).send().await.unwrap();
            assert_eq!(r.status().as_u16(), 423, "{} {} tidak ditolak 423", method, url);
        }
        {
            let conn = lock_db(&st);
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM pool_keys", [], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "key pool terhapus saat terkunci");
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM gateway_keys", [], |r| r.get(0)).unwrap();
            assert_eq!(n, 1, "key gateway terhapus saat terkunci");
        }
        drop(st);

        // Marker mode saja + plaintext: pulih sendiri saat start.
        let (_d2, db2) = tmp_dir_db("v011-parsial");
        let st = test_state(&db2);
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('openrouter','OR 1','sk-plain-parsial',1)", []).unwrap();
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
            let _ = conn.execute("DELETE FROM kv WHERE k IN ('encryption_salt','encryption_verifier')", []);
        }
        drop(st);
        let st = test_state(&db2);
        {
            let conn = lock_db(&st);
            assert!(!migration_needed_db(&conn), "marker parsial plaintext masih terkunci");
            assert_eq!(kv_get(&conn, "encryption_mode").as_deref(), Some("none-v1"));
            let raw: String = conn.query_row("SELECT api_key FROM pool_keys LIMIT 1", [], |r| r.get(0)).unwrap();
            assert_eq!(raw, "sk-plain-parsial");
        }
        // Marker parsial tapi masih ada nilai enc:v1: TIDAK dibersihkan.
        {
            let conn = lock_db(&st);
            let salt2 = urandom_bytes(16);
            let key2 = derive_master("password-parsial", &salt2).unwrap();
            conn.execute("UPDATE pool_keys SET api_key=?1", params![encrypt_with(&key2, "sk-masih-enc")]).unwrap();
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
            let _ = conn.execute("DELETE FROM kv WHERE k IN ('encryption_salt','encryption_verifier')", []);
            assert!(!recover_partial_encryption_marker(&conn),
                "marker dibersihkan padahal nilai enc masih ada");
            assert!(migration_needed_db(&conn));
        }
        drop(st);

        // Duplikat UNIQUE sesudah dekripsi digabungkan, bukan error mentah.
        let (_d3, db3) = tmp_dir_db("v011-duplikat");
        let st = test_state(&db3);
        let salt3 = urandom_bytes(16);
        let key3 = derive_master("password-duplikat", &salt3).unwrap();
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('openrouter','Plain','sk-sama-011',1)", []).unwrap();
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('openrouter','Enc',?1,0)",
                params![encrypt_with(&key3, "sk-sama-011")]).unwrap();
            conn.execute("INSERT INTO gateway_keys(name,api_key,enabled) VALUES('gw-plain','sk-gw-sama',1)", []).unwrap();
            conn.execute("INSERT INTO gateway_keys(name,api_key,enabled) VALUES('gw-enc',?1,1)",
                params![encrypt_with(&key3, "sk-gw-sama")]).unwrap();
            kv_set(&conn, "encryption_salt", &b64_encode(&salt3));
            kv_set(&conn, "encryption_verifier", &encrypt_with(&key3, "neko-verify-v1"));
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
        }
        let base = spawn(st.clone()).await;
        let r = c.post(format!("{}/api/migrate-decrypt", base)).header(auth.0, auth.1)
            .json(&json!({"password":"password-duplikat"})).send().await.unwrap();
        assert_eq!(r.status(), 200, "migrasi duplikat gagal");
        let v: Value = r.json().await.unwrap();
        assert!(v["duplicates_merged"].as_u64().unwrap() >= 2, "duplikat tidak digabungkan: {}", v);
        {
            let conn = lock_db(&st);
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner='openrouter'", [], |r| r.get(0)).unwrap();
            assert_eq!(n, 1);
            let raw: String = conn.query_row("SELECT api_key FROM pool_keys LIMIT 1", [], |r| r.get(0)).unwrap();
            assert_eq!(raw, "sk-sama-011");
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM gateway_keys", [], |r| r.get(0)).unwrap();
            assert_eq!(n, 1);
            assert!(!migration_needed_db(&conn));
        }
        drop(st);

        // Endpoint config lama 404.
        let (_d4, db4) = tmp_dir_db("v011-config");
        let base = spawn(test_state(&db4)).await;
        for id in ["azure", "bedrock", "vertex"] {
            let r = c.put(format!("{}/api/provider-config/{}", base, id))
                .header("Authorization", concat!("Bearer ", "sk-test-local"))
                .json(&json!({"config":{}})).send().await.unwrap();
            assert_eq!(r.status(), 404, "provider-config {} harus 404", id);
        }

        // Rotasi tidak membuang backup pengaman migrasi/cleanup.
        let (dir5, _db5) = tmp_dir_db("v011-rotasi");
        let bdir = std::path::Path::new(&dir5).join("backups");
        std::fs::create_dir_all(&bdir).unwrap();
        for prefix in ["pre-migrate-decrypt", "pre-v010-cleanup"] {
            let name = backup_name(prefix);
            assert!(valid_backup_name(&name), "nama backup pengaman tidak valid: {}", name);
            std::fs::write(bdir.join(&name), "pengaman").unwrap();
        }
        for _ in 0..9 {
            std::fs::write(bdir.join(backup_name("backup")), "biasa").unwrap();
        }
        rotate_backups(&bdir, 7, &[]);
        let names: Vec<String> = std::fs::read_dir(&bdir).unwrap()
            .filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.iter().filter(|n| n.starts_with("pre-migrate-decrypt")).count(), 1,
            "backup pre-migrate terotasi keluar: {:?}", names);
        assert_eq!(names.iter().filter(|n| n.starts_with("pre-v010-cleanup")).count(), 1,
            "backup pre-cleanup terotasi keluar: {:?}", names);
        assert_eq!(names.iter().filter(|n| n.starts_with("backup-")).count(), 7,
            "rotasi backup biasa berubah: {:?}", names);

        // UI: pilih semua terlihat, bulk jujur, draft, config retry.
        let html = dashboard_html();
        for needle in ["poolVisibleKeys(ownerAll)", "bulkResultSummary(d, delKeys",
                       "bulkResultSummary(d, disKeys", "captureDrafts(box)",
                       "restoreDrafts(box, state.poolDrafts)",
                       "<option value=\"ollama\">Ollama</option>",
                       "Nonaktifkan \" + disKeys.length"] {
            assert!(html.contains(needle), "dashboard kehilangan: {}", needle);
        }
        assert!(!html.contains("tab Provider"), "pesan basi tab Provider di dashboard");
    }

    // ---------- Fase A perbaikan backend v0.10.1 ----------
    #[test]
    fn fasea_unit_media_shuffle_bulk_combo_period() {
        // Media URL dari base chat ke endpoint media sejajar.
        let t = mock_target("openai", "openai", "https://api.contoh.com/v1/chat/completions", "m");
        assert_eq!(media_url(&t, "embeddings"), "https://api.contoh.com/v1/embeddings");
        assert_eq!(media_url(&t, "images/generations"), "https://api.contoh.com/v1/images/generations");
        assert_eq!(media_url(&t, "audio/speech"), "https://api.contoh.com/v1/audio/speech");
        assert_eq!(media_url(&t, "videos/generations"), "https://api.contoh.com/v1/videos/generations");
        assert_eq!(media_url(&t, "videos"), "https://api.contoh.com/v1/videos");
        assert_eq!(media_url(&t, "audio/voices"), "https://api.contoh.com/v1/audio/voices");
        let t = mock_target("anthropic", "anthropic", "https://api.anthropic.com/v1/messages", "m");
        assert_eq!(media_url(&t, "embeddings"), "https://api.anthropic.com/v1/embeddings");
        assert_eq!(models_url("https://api.anthropic.com/v1/messages", "anthropic"),
            "https://api.anthropic.com/v1/models");
        assert_eq!(models_url("http://127.0.0.1:11434", "ollama"),
            "http://127.0.0.1:11434/api/tags");
        assert_eq!(models_url("http://127.0.0.1:11434/v1", "ollama"),
            "http://127.0.0.1:11434/api/tags");
        assert_eq!(models_url("http://127.0.0.1:11434/api/tags", "ollama"),
            "http://127.0.0.1:11434/api/tags");
        // Random combo: permutasi penuh, bukan hanya rotasi.
        let base: Vec<String> = (0..6).map(|i| format!("p/m{}", i)).collect();
        let rotations: Vec<Vec<String>> = (0..6).map(|n| {
            let mut v = base.clone(); v.rotate_left(n); v
        }).collect();
        let mut saw_non_rotation = false;
        for seed in 1..50u64 {
            let mut v = base.clone();
            shuffle_members(&mut v, seed.wrapping_mul(0x2545f4914f6cdd1d));
            let mut sorted = v.clone(); sorted.sort();
            assert_eq!(sorted, base, "shuffle harus permutasi utuh");
            if !rotations.contains(&v) { saw_non_rotation = true; }
        }
        assert!(saw_non_rotation, "random combo masih rotasi saja");
        // Bulk parse: JSON multi-baris utuh, key berisi | tidak terpotong.
        let entries = parse_bulk_entries(
            "{\n  \"client_email\": \"a@b.c\",\n  \"private_key\": \"-----BEGIN-----x|y\"\n}\nsk-abc|def-123\nnama|sk-xyz\n\n{\"rusak\":");
        assert_eq!(entries.len(), 5);
        assert!(entries[0].error.is_none());
        let v: Value = serde_json::from_str(&entries[0].key).unwrap();
        assert_eq!(v["client_email"], "a@b.c");
        assert_eq!(entries[1].key, "sk-abc|def-123");
        assert_eq!(entries[1].label, None);
        assert_eq!(entries[2].label.as_deref(), Some("nama"));
        assert_eq!(entries[2].key, "sk-xyz");
        assert_eq!(entries[3].error.as_deref(), Some("kosong"));
        assert!(entries[4].error.is_some(), "JSON rusak harus gagal per baris");
        // Combo lama berbagai bentuk members.
        assert_eq!(parse_combo_members("[\"a/m1\",\"b/m2\"]"), vec!["a/m1", "b/m2"]);
        assert_eq!(parse_combo_members("{\"models\":[\"a/m1\"]}"), vec!["a/m1"]);
        assert_eq!(parse_combo_members("[{\"id\":\"a/m1\"},{\"model\":\"b/m2\"}]"),
            vec!["a/m1", "b/m2"]);
        // Cooldown koneksi pendek, periode total/kosong.
        assert!(cooldown_secs(0, 0) > 0 && cooldown_secs(0, 0) <= 60);
        assert_eq!(normalized_period("total").as_deref(), Some("total"));
        assert_eq!(normalized_period("").as_deref(), Some("total"));
        assert_eq!(period_start("total"), 0);
        assert_eq!(period_start(""), 0);
        assert!(normalized_period("ngawur").is_none());
        // Origin kredensial tersimpan.
        assert!(same_origin("https://api.contoh.com/v1", "https://api.contoh.com:443/v1/models"));
        assert!(!same_origin("https://api.contoh.com/v1", "http://api.contoh.com/v1"));
        assert!(!same_origin("https://api.contoh.com/v1", "https://jahat.contoh.com/v1"));
    }

    #[tokio::test]
    async fn fasea_combo_custom_test_dan_edit_key() {
        // Dua mock upstream yang mencatat header auth yang diterima.
        let seen1 = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let seen2 = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let mk = |seen: Arc<Mutex<Vec<(String, String)>>>| {
            Router::new()
                .route("/v1/models", get(move |h: HeaderMap| {
                    let seen = seen.clone();
                    async move {
                        lock(&seen).push((
                            h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string(),
                            h.get("x-secret").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()));
                        Json(json!({"data":[{"id":"m1"},{"id":"m2"}]}))
                    }
                }))
                .route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
                    Json(json!({"id":"x","model":b["model"],
                        "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1}}))
                }))
        };
        let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up1 = format!("http://{}/v1", l1.local_addr().unwrap());
        let router1 = mk(seen1.clone());
        tokio::spawn(async move { axum::serve(l1, router1).await.unwrap() });
        let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up2 = format!("http://{}/v1", l2.local_addr().unwrap());
        let router2 = mk(seen2.clone());
        tokio::spawn(async move { axum::serve(l2, router2).await.unwrap() });
        let db = tmp_db("fasea-combo-custom");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"FaseA","prefix":"fasea","base_url":up1,"api_key":"sk-tersimpan",
                "format":"openai","models":["m1","m2"],"headers":{"x-secret":"rahasia-tersimpan"},"enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let cid = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        // Tes ke host baru tanpa kredensial eksplisit: tersimpan tidak ikut.
        let v: Value = c.post(format!("{}/api/custom-providers/test", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":up2,"api_key":"","format":"openai","custom_id":cid}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true, "{}", v);
        {
            let seen = lock(&seen2);
            assert_eq!(seen.last().unwrap().0, "", "key tersimpan bocor ke host baru: {:?}", seen);
            assert_eq!(seen.last().unwrap().1, "", "header tersimpan bocor ke host baru");
        }
        // Fetch-models sama; kredensial eksplisit boleh dikirim.
        let v: Value = c.post(format!("{}/api/custom-providers/fetch-models", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":up2,"api_key":"sk-eksplisit","format":"openai","custom_id":cid,
                "headers":{"x-secret":"eksplisit"}}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true);
        {
            let seen = lock(&seen2);
            assert_eq!(seen.last().unwrap().0, "Bearer sk-eksplisit");
            assert_eq!(seen.last().unwrap().1, "eksplisit");
        }
        // Origin sama: kredensial tersimpan boleh dipakai.
        let v: Value = c.post(format!("{}/api/custom-providers/test", base)).header(auth.0, auth.1)
            .json(&json!({"base_url":up1,"api_key":"","format":"openai","custom_id":cid}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["ok"], true);
        {
            let seen = lock(&seen1);
            assert_eq!(seen.last().unwrap().0, "Bearer sk-tersimpan");
            assert_eq!(seen.last().unwrap().1, "rahasia-tersimpan");
        }
        // Combo alias models, duplikat 409, konfirmasi overwrite.
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combofasea","models":["fasea/m1"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "alias models ditolak");
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combofasea","members":["fasea/m2"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 409, "combo sama tanpa konfirmasi harus 409");
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combofasea","members":["fasea/m2"],"strategy":"random",
                "confirm_overwrite":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v[0]["members"][0], "fasea/m2");
        // Member tidak sah: kosong, model kosong, provider media, siklus.
        for members in [json!([""]), json!(["fasea/"]), json!(["el/sonic-2"]),
                        json!(["tidakada/m1"]), json!(["combojahat"])] {
            let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
                .json(&json!({"name":"combojahat","members":members,"strategy":"fallback"}))
                .send().await.unwrap();
            assert_eq!(r.status(), 400, "member {} harus ditolak", members);
        }
        // Combo berisi combo sah.
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"comboinduk","members":["combofasea","fasea/m1"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "combo berisi combo sah ditolak");
        // Edit custom ganti key: key lama dinonaktifkan, bukan menambah.
        let owner = format!("custom:{}", cid);
        c.post(format!("{}/api/pool/{}/keys/bulk", base, owner)).header(auth.0, auth.1)
            .json(&json!({"text":"sk-kedua"})).send().await.unwrap();
        let r = c.put(format!("{}/api/custom-providers/{}", base, cid)).header(auth.0, auth.1)
            .json(&json!({"name":"FaseA","prefix":"fasea","base_url":up1,"api_key":"sk-baru",
                "format":"openai","models":["m1","m2"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["key_replaced"], true, "{}", v);
        assert_eq!(v["enabled_accounts"], 1, "edit key menambah enabled: {}", v);
        assert_eq!(v["accounts"], 3, "accounts hitung semua key tersimpan: {}", v);
        assert!(v["disabled_old_keys"].as_i64().unwrap() >= 2);
        let v: Value = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let keys = v["keys"].as_array().unwrap();
        let enabled: Vec<&Value> = keys.iter().filter(|k| k["enabled"] == true).collect();
        assert_eq!(enabled.len(), 1);
        let kid = enabled[0]["id"].as_i64().unwrap();
        let v: Value = c.get(format!("{}/api/pool/keys/{}/reveal", base, kid)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["api_key"], "sk-baru");
        // Bulk JSON multi-baris + key berisi pipa + duplikat/kosong/rusak.
        let text = "{\n \"client_email\":\"a@b.c\",\n \"private_key\":\"x|y\"\n}\nsk-pipa|tetap\nsk-baru\n\n{\"rusak\":";
        let v: Value = c.post(format!("{}/api/pool/{}/keys/bulk", base, owner)).header(auth.0, auth.1)
            .json(&json!({"text":text})).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["added"], 2, "bulk: {}", v);
        assert_eq!(v["duplicates"], 1);
        assert_eq!(v["empty"], 1);
        assert_eq!(v["failed"], 1);
    }

    #[tokio::test]
    async fn fasea_media_fallback_special_dan_cooldown_koneksi() {
        let upstream = Router::new()
            .route("/v1/embeddings", post(|h: HeaderMap, Json(b): Json<Value>| async move {
                let a = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                if a.contains("key-satu") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"key salah"}}))).into_response();
                }
                Json(json!({"data":[{"embedding":[0.1]}],"model":b["model"],
                    "usage":{"prompt_tokens":2,"total_tokens":2}})).into_response()
            }))
            .route("/v1/images/generations", post(|h: HeaderMap| async move {
                let a = h.get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                if a.contains("img-satu") {
                    return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error":{"message":"boom"}}))).into_response();
                }
                Json(json!({"data":[{"url":"http://x/y.png"}]})).into_response()
            }))
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"claude-mock"}]})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("fasea-media");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Base chat completions: embeddings harus ke /v1/embeddings dan
        // fallback key 401 ke key berikutnya.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"MediaKu","prefix":"mediaku","base_url":up,"api_key":"key-satu",
                "format":"openai","models":["emb-1","img-1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let cid = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        c.post(format!("{}/api/pool/custom:{}/keys/bulk", base, cid)).header(auth.0, auth.1)
            .json(&json!({"text":"key-dua"})).send().await.unwrap();
        let r = c.post(format!("{}/v1/embeddings", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mediaku/emb-1","input":"hai"})).send().await.unwrap();
        assert_eq!(r.status(), 200, "media fallback 401 gagal");
        // Gambar fallback 500 ke key berikutnya (custom terpisah).
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"ImgKu","prefix":"imgku","base_url":up,"api_key":"img-satu",
                "format":"openai","models":["img-1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let cid2 = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        c.post(format!("{}/api/pool/custom:{}/keys/bulk", base, cid2)).header(auth.0, auth.1)
            .json(&json!({"text":"img-dua"})).send().await.unwrap();
        let r = c.post(format!("{}/v1/images/generations", base)).header(auth.0, auth.1)
            .json(&json!({"model":"imgku/img-1","prompt":"kucing"})).send().await.unwrap();
        assert_eq!(r.status(), 200, "media fallback 500 gagal");
        // Model media kosong dan prefix lama ditolak jujur.
        let r = c.post(format!("{}/v1/embeddings", base)).header(auth.0, auth.1)
            .json(&json!({"model":"mediaku/","input":"hai"})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        let r = c.post(format!("{}/v1/embeddings", base)).header(auth.0, auth.1)
            .json(&json!({"model":"","input":"hai"})).send().await.unwrap();
        assert_eq!(r.status(), 400);
        for model in ["azure/dep-1", "br/model-1", "vertex/gemini-2.5-flash",
                      "gemini-web/gemini-image", "uc/seedream-v4.5"] {
            let r = c.post(format!("{}/v1/images/generations", base)).header(auth.0, auth.1)
                .json(&json!({"model":model,"prompt":"x"})).send().await.unwrap();
            assert_eq!(r.status(), 404, "media lama {} harus 404", model);
        }
        // Tes pool Anthropic: base /v1/messages -> /v1/models.
        let anth_base = up.replace("/v1/chat/completions", "/v1/messages");
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"AnthKu","prefix":"anthku","base_url":anth_base,"api_key":"sk-anth",
                "format":"anthropic","models":["claude-mock"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let cid3 = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        let v: Value = c.post(format!("{}/api/pool/custom:{}/test-all", base, cid3))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["results"][0]["ok"], true, "tes anthropic URL salah: {}", v);
        // Gagal koneksi: cooldown pendek dan model berstatus istirahat.
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"MatiKu","prefix":"matiku","base_url":"http://127.0.0.1:9/v1",
                "api_key":"sk-mati","format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"matiku/m1","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 502);
        let v: Value = c.get(format!("{}/api/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let row = v["data"].as_array().unwrap().iter()
            .find(|m| m["id"] == "matiku/m1").expect("model matiku tampil");
        assert_eq!(row["status"], "istirahat", "semua key cooldown bukan aktif: {}", row);
        assert_eq!(row["catalog"], true);
        assert!(row.get("passthrough").is_some());
        assert_eq!(row["pricing_known"], false);
        assert_eq!(row["pricing_status"], "tanpa_harga");
    }

    #[tokio::test]
    async fn fasea_auth_global_gateway_restriksi() {
        let upstream = Router::new().route("/v1/chat/completions",
            post(|Json(b): Json<Value>| async move {
                Json(json!({"id":"x","model":b["model"],
                    "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1}}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("fasea-gateway");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"GwKu","prefix":"gwku","base_url":up,"api_key":"sk-gwku",
                "format":"openai","models":["m1","m2"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combogw","members":["gwku/m1"],"strategy":"fallback"}))
            .send().await.unwrap();
        // Gateway hanya boleh gwku/m1: daftar tersaring, combo lolos
        // karena member sah, m2 ditolak, model kosong ditolak.
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"terbatas","allowed_models":["gwku/m1"],"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw = v["api_key"].as_str().unwrap().to_string();
        assert_eq!(v["period"], "total");
        let v: Value = c.get(format!("{}/v1/models", base))
            .header("Authorization", format!("Bearer {}", gw))
            .send().await.unwrap().json().await.unwrap();
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter()
            .filter_map(|m| m["id"].as_str()).collect();
        assert!(ids.contains(&"gwku/m1"), "daftar gateway: {:?}", ids);
        assert!(ids.contains(&"combogw"), "combo member sah harus tampil: {:?}", ids);
        assert!(!ids.contains(&"gwku/m2"), "model terlarang bocor: {:?}", ids);
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"combogw","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "combo member sah ditolak gateway");
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"gwku/m2","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 403);
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "model kosong harus ditolak");
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "model hilang harus ditolak");
        // Auth global: 30 key salah berbeda, berikutnya 429, key benar lolos.
        let db2 = tmp_db("fasea-auth-global");
        let base2 = spawn(test_state(&db2)).await;
        for i in 0..30 {
            let r = c.get(format!("{}/v1/models", base2))
                .header("Authorization", format!("Bearer salah-{}", i))
                .send().await.unwrap();
            assert_eq!(r.status(), 401, "percobaan {}", i);
        }
        let r = c.get(format!("{}/v1/models", base2))
            .header("Authorization", "Bearer salah-lain-lagi")
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "key salah berbeda harus kena bucket global");
        let r = c.get(format!("{}/api/status", base2))
            .header("Authorization", "Bearer salah-dashboard")
            .send().await.unwrap();
        assert_eq!(r.status(), 401, "bucket local terpisah dari gateway, bukan ikut 429");
        let r = c.get(format!("{}/v1/models", base2)).header(auth.0, auth.1)
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "key benar tidak boleh ikut terkunci");
    }

    #[tokio::test]
    async fn fasea_bulk_enable_pricing_gateway_cookie_status() {
        let upstream = Router::new().route("/v1/models", get(|| async {
            (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"key salah"}})))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("fasea-status");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let r = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"StatusKu","prefix":"statusku","base_url":up,"api_key":"sk-satu",
                "format":"openai","models":["m1"],"headers":{},"enabled":true}))
            .send().await.unwrap();
        let cid = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        let owner = format!("custom:{}", cid);
        // Nonaktifkan lalu aktifkan massal lewat bulk action enable.
        let v: Value = c.get(format!("{}/api/pool", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let kid = v["keys"][0]["id"].as_i64().unwrap();
        let v: Value = c.post(format!("{}/api/pool/bulk", base)).header(auth.0, auth.1)
            .json(&json!({"owner":owner,"action":"disable","ids":[kid]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["succeeded"], 1, "{}", v);
        // Tes semua hanya key aktif: key nonaktif dilewati.
        let v: Value = c.post(format!("{}/api/pool/{}/test-all", base, owner))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 0, "tes semua: {}", v);
        assert_eq!(v["skipped_disabled"], 1);
        let cooldown: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT cooldown_until FROM pool_keys WHERE id=?1",
                params![kid], |r| r.get(0)).unwrap() };
        assert_eq!(cooldown, 0, "tes massal meng-cooldown key nonaktif");
        // Alert pool tidak muncul untuk key semua nonaktif.
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(!v["alerts"].as_array().unwrap().iter()
            .any(|a| a["owner"] == owner), "alert key nonaktif muncul: {}", v["alerts"]);
        assert_eq!(v["custom_providers_total"], 1, "custom_providers_total: {}", v);
        assert_eq!(v["custom_providers_total"], 1);
        let v: Value = c.post(format!("{}/api/pool/bulk", base)).header(auth.0, auth.1)
            .json(&json!({"owner":owner,"action":"enable","ids":[kid]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["succeeded"], 1, "bulk enable gagal: {}", v);
        let enabled: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT enabled FROM pool_keys WHERE id=?1",
                params![kid], |r| r.get(0)).unwrap() };
        assert_eq!(enabled, 1);
        // Health label jujur mengikuti label key saat ini.
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO health_results(owner,key_id,label,ok,status,checked_at) VALUES(?1,?2,'Label Lama',1,200,?3)",
              params![owner, kid, now_secs()]).unwrap();
          conn.execute("UPDATE pool_keys SET label='Label Baru' WHERE id=?1", params![kid]).unwrap(); }
        let v: Value = c.get(format!("{}/api/health", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let item = v["items"].as_array().unwrap().iter()
            .find(|i| i["key_id"] == kid).expect("health item");
        assert_eq!(item["label"], "Label Baru");
        assert_eq!(item["health_status"], "sehat");
        // Quota warning bisa didismiss dan tidak dobel.
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO quota_cache(owner,key_id,label,available,remaining_val,unit,checked_at) VALUES(?1,?2,'x',1,0,'USD',?3)",
              params![owner, kid, now_secs()]).unwrap(); }
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let warnings = v["quota_warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "quota warning dobel: {}", v["quota_warnings"]);
        let qid = warnings[0]["id"].as_str().unwrap().to_string();
        let qfp = warnings[0]["fingerprint"].as_str().unwrap().to_string();
        let quota_alerts = v["alerts"].as_array().unwrap().iter()
            .filter(|a| a["id"] == qid).count();
        assert_eq!(quota_alerts, 1);
        c.post(format!("{}/api/alerts/dismiss", base)).header(auth.0, auth.1)
            .json(&json!({"id":qid,"fingerprint":qfp,"level":"critical"}))
            .send().await.unwrap();
        let v: Value = c.get(format!("{}/api/status", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(v["quota_warnings"].as_array().unwrap().is_empty(),
            "quota warning tidak bisa didismiss: {}", v["quota_warnings"]);
        assert!(!v["alerts"].as_array().unwrap().iter().any(|a| a["id"] == qid));
        // Endpoint lama 404, tidak diklaim aktif.
        for id in ["gemini-web", "muse-web", "uc-web"] {
            let r = c.post(format!("{}/api/providers/{}/cookie", base, id)).header(auth.0, auth.1)
                .json(&json!({"cookie":"cookie-rahasia"})).send().await.unwrap();
            assert_eq!(r.status(), 404, "cookie {} harus 404", id);
        }
        let r = c.get(format!("{}/api/providers", base)).header(auth.0, auth.1)
            .send().await.unwrap();
        assert_eq!(r.status(), 404);
        let v: Value = c.get(format!("{}/api/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(!v["data"].as_array().unwrap().iter()
            .any(|m| m["id"].as_str().unwrap_or("").starts_with("gemini-web/")));
        // Gateway create enabled=false dihormati, periode kosong/total,
        // status kedaluwarsa benar di JSON.
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"mati","enabled":false,"period":""}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["enabled"], false, "{}", v);
        assert_eq!(v["status"], "nonaktif");
        assert_eq!(v["period"], "total");
        let past = now_secs() - 10;
        c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"kedaluwarsa","enabled":true,"period":"total","expires_at":past}))
            .send().await.unwrap();
        let v: Value = c.get(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let row = v["items"].as_array().unwrap().iter()
            .find(|i| i["name"] == "kedaluwarsa").unwrap();
        assert_eq!(row["status"], "kedaluwarsa", "{}", row);
        assert_eq!(row["expired"], true);
        assert_eq!(row["period"], "total");
        // Harga default terhapus tidak bangkit sesudah restart.
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[],"delete_items":[{"provider":"openai","model":"gpt-4o"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        // Usage model tanpa harga ditandai dan biaya estimasi konsisten.
        { let conn = lock_db(&st);
          conn.execute("INSERT INTO usage(ts,provider,model,status,tokens_in,tokens_out,gateway_key_id) VALUES(?1,'statusku','m1',200,1000000,1000000,0)",
              params![now_secs()]).unwrap(); }
        let v: Value = c.get(format!("{}/api/usage/analytics", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(!v["pricing"].as_array().unwrap().iter()
            .any(|p| p["provider"] == "openai" && p["model"] == "gpt-4o"));
        let row = v["by_model"].as_array().unwrap().iter()
            .find(|m| m["provider"] == "statusku").expect("usage statusku");
        assert_eq!(row["pricing_known"], false);
        assert_eq!(row["pricing_status"], "tanpa_harga");
        assert_eq!(row["cost_estimated"], true);
        assert!((row["cost_usd"].as_f64().unwrap() - 4.0).abs() < 0.001,
            "biaya tanpa harga harus default gateway 1+3: {}", row);
        let base2 = spawn(test_state(&db)).await;
        let v: Value = c.get(format!("{}/api/usage/analytics", base2)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        assert!(!v["pricing"].as_array().unwrap().iter()
            .any(|p| p["provider"] == "openai" && p["model"] == "gpt-4o"),
            "harga default terhapus bangkit lagi");
    }

    // ---------- Review putaran 1 v0.11.0 ----------
    #[test]
    fn review1_unit_exact_pricing_bulk_media_auth() {
        assert!(model_entry_allowed(&["oc/m1".into()], "oc/m1"));
        assert!(!model_entry_allowed(&["oc".into()], "oc/m1"));
        assert!(!model_entry_allowed(&["oc/m1".into()], "oc/m1/sub"));
        assert!(model_entry_allowed(&["oc/*".into()], "oc/m1"));
        assert!(model_entry_allowed(&["*".into()], "oc/m1"));
        let mut map = HashMap::new();
        map.insert(("openai".to_string(), "gpt-x".to_string()), (100.0, 100.0));
        assert!(pricing_known(&map, "openai", "gpt-x"));
        assert!(!pricing_known(&map, "groq", "gpt-x"));
        assert_eq!(cost_from_map(&map, "groq", "gpt-x", 1_000_000, 0, false), 0.0);
        let entries = parse_bulk_entries(
            "Key Utama|Bearer sk-satu\n{\"a\":1} ekstra\nsk-dua\nbearer sk-tiga");
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].label.as_deref(), Some("Key Utama"));
        assert_eq!(entries[0].key, "sk-satu");
        assert!(entries[1].error.is_some(), "JSON ekstra harus gagal sendiri");
        assert_eq!(entries[2].key, "sk-dua");
        assert_eq!(entries[2].error, None);
        assert_eq!(entries[3].key, "sk-tiga");
        assert_eq!(models_url("https://api.anthropic.com/v1/messages?beta=true", "anthropic"),
            "https://api.anthropic.com/v1/models?beta=true");
        let brave = mock_target("custom:9", "openai",
            "https://api.contoh.com/v1", "");
        assert_eq!(media_url(&brave, "search"),
            "https://api.contoh.com/v1/search");
        assert!(media_unsupported_reason(&brave, "search").is_none());
        let gem = mock_target("custom:10", "gemini",
            "https://api.contoh.com/v1beta/models", "m");
        assert!(media_unsupported_reason(&gem, "images/generations").is_some());
        assert!(media_unsupported_reason(&gem, "embeddings").is_none());
        assert!(estimate_prompt_tokens(&json!({"messages":[
            {"role":"user","content":"halo dunia ini prompt"}]})) >= 1);
        let db = tmp_db("review1-auth-unit");
        let st = test_state(&db);
        for _ in 0..30 { auth_record(&st, "gateway", false); }
        assert!(!auth_rate_ok(&st, "gateway"));
        assert!(auth_rate_ok(&st, "local"));
        auth_record(&st, "gateway", true);
        assert!(!auth_rate_ok(&st, "gateway"), "sukses mereset bucket");
    }

    #[tokio::test]
    async fn review1_gateway_combo_filter_hardcap_exact() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions", post(move |Json(b): Json<Value>| {
                let seen = seen2.clone();
                async move {
                    seen.lock().unwrap().push(b["model"].as_str().unwrap_or("").to_string());
                    Json(json!({"id":"x","model":b["model"],
                        "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1}}))
                }
            }))
            .route("/v1/embeddings", post(|Json(b): Json<Value>| async move {
                Json(json!({"data":[{"embedding":[0.1]}],"model":b["model"],
                    "usage":{"prompt_tokens":2,"total_tokens":2}}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("review1-gateway-combo");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"GwKu","prefix":"gwku","base_url":up,"api_key":"sk-gwku",
                "format":"openai","models":["m1","m2"],"headers":{},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        let cid = v["id"].as_i64().unwrap();
        c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combogw","members":["gwku/m2","gwku/m1"],"strategy":"fallback"}))
            .send().await.unwrap();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"terbatas","allowed_models":["gwku/m1"],"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"combogw","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(*seen.lock().unwrap(), vec!["m1".to_string()],
            "member combo terlarang ikut dicoba chat");
        let r = c.post(format!("{}/v1/embeddings", base))
            .header("Authorization", format!("Bearer {}", gw))
            .json(&json!({"model":"combogw","input":"hai"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "media combo member sah ditolak");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["model"], "m1", "media combo member terlarang: {}", v);
        let v: Value = c.get(format!("{}/v1/models", base))
            .header("Authorization", format!("Bearer {}", gw))
            .send().await.unwrap().json().await.unwrap();
        let combo = v["data"].as_array().unwrap().iter()
            .find(|m| m["id"] == "combogw").expect("combo tampil");
        assert_eq!(combo["members"], json!(["gwku/m1"]), "members bocor: {}", combo);
        let v: Value = c.get(format!("{}/v1/models/combogw", base))
            .header("Authorization", format!("Bearer {}", gw))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["members"], json!(["gwku/m1"]));
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"prefixsaja","allowed_models":["gwku"],"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_prefix = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw_prefix))
            .json(&json!({"model":"gwku/m1","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 403, "allowed_models prefix lolos");
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"sempit","limit_tokens":100,"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_cap = v["api_key"].as_str().unwrap().to_string();
        let before = seen.lock().unwrap().len();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw_cap))
            .json(&json!({"model":"gwku/m1","max_tokens":4096,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "estimasi melewati limit token lolos");
        assert_eq!(seen.lock().unwrap().len(), before);
        c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[{"provider":format!("custom:{}", cid),"model":"m1",
                "input_usd_per_1m":1000.0,"output_usd_per_1m":1000.0}]}))
            .send().await.unwrap();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"usd","limit_usd":0.001,"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_usd = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw_usd))
            .json(&json!({"model":"gwku/m1","max_tokens":100,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "estimasi melewati limit USD lolos");
    }

    #[tokio::test]
    async fn review1_auth_bucket_terpisah_paused_tidak_reset() {
        let db = tmp_db("review1-auth-bucket");
        let base = spawn(test_state(&db)).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"pause","enabled":false,"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_pause = v["api_key"].as_str().unwrap().to_string();
        let v: Value = c.post(format!("{}/api/gateway-keys", base)).header(auth.0, auth.1)
            .json(&json!({"name":"aktif","period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_ok = v["api_key"].as_str().unwrap().to_string();
        for i in 0..30 {
            let r = c.get(format!("{}/v1/models", base))
                .header("Authorization", format!("Bearer salah-gw-{}", i))
                .send().await.unwrap();
            assert_eq!(r.status(), 401);
        }
        let r = c.get(format!("{}/v1/models", base))
            .header("Authorization", format!("Bearer {}", gw_ok))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "gateway valid ikut terkunci");
        let r = c.get(format!("{}/v1/models", base))
            .header("Authorization", format!("Bearer {}", gw_pause))
            .send().await.unwrap();
        assert_eq!(r.status(), 403);
        let r = c.get(format!("{}/v1/models", base))
            .header("Authorization", "Bearer salah-lagi")
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "bucket gateway tereset key valid/pause");
        let r = c.get(format!("{}/api/status", base))
            .header("Authorization", "Bearer salah-local")
            .send().await.unwrap();
        assert_eq!(r.status(), 401, "bucket local ikut terkunci gateway");
    }

    #[tokio::test]
    async fn review1_custom_origin_key_header_status() {
        let mk_upstream = || Router::new()
            .route("/v1/chat/completions", post(|Json(b): Json<Value>| async move {
                Json(json!({"id":"x","model":b["model"],
                    "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1}}))
            }))
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"m1"}]})) }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up1 = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, mk_upstream()).await.unwrap() });
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up2 = format!("http://{}/v1", listener2.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener2, mk_upstream()).await.unwrap() });
        let db = tmp_db("review1-custom-origin");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.post(format!("{}/api/custom-providers", base)).header(auth.0, auth.1)
            .json(&json!({"name":"OriginKu","prefix":"originku","base_url":up1,
                "api_key":"sk-lama","format":"openai","models":["m1"],
                "headers":{"X-Api-Key":"header-rahasia"},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        let cid = v["id"].as_i64().unwrap();
        let v: Value = c.put(format!("{}/api/custom-providers/{}", base, cid))
            .header(auth.0, auth.1)
            .json(&json!({"name":"OriginKu","prefix":"originku","base_url":up1,
                "api_key":"sk-lama","format":"openai","models":["m1"],
                "headers":{"x-api-key":"••••••••"},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["key_replaced"], false, "key sama diklaim diganti: {}", v);
        assert_eq!(v["disabled_old_keys"], 0);
        let stored: String = { let conn = lock_db(&st);
            conn.query_row("SELECT headers FROM custom_providers WHERE id=?1",
                params![cid], |r| r.get(0)).unwrap() };
        assert!(stored.contains("header-rahasia"), "placeholder CI gagal: {}", stored);
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"comboorig","members":["originku/tidak-ada"],"strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "combo custom luar katalog lolos");
        let v: Value = c.put(format!("{}/api/custom-providers/{}", base, cid))
            .header(auth.0, auth.1)
            .json(&json!({"name":"OriginKu","prefix":"originku","base_url":up2,
                "api_key":"","format":"openai","models":["m1"],
                "headers":{"x-api-key":"••••••••"},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["disabled_old_keys"], 1, "origin baru key lama aktif: {}", v);
        assert_eq!(v["accounts"], 1);
        assert_eq!(v["enabled_accounts"], 0);
        assert_eq!(v["has_key"], true);
        let stored: String = { let conn = lock_db(&st);
            conn.query_row("SELECT headers FROM custom_providers WHERE id=?1",
                params![cid], |r| r.get(0)).unwrap() };
        assert!(!stored.contains("header-rahasia"), "header lama ke host baru");
        let r = c.post(format!("{}/v1/chat/completions", base)).header(auth.0, auth.1)
            .json(&json!({"model":"originku/m1","messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 401);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["error"]["code"], "pool_disabled", "{}", v);
        assert!(!v["error"]["message"].as_str().unwrap().contains("0 detik"));
        let v: Value = c.get(format!("{}/api/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let row = v["data"].as_array().unwrap().iter()
            .find(|m| m["id"] == "originku/m1").expect("model tampil");
        assert_eq!(row["status"], "nonaktif", "{}", row);
        let v: Value = c.put(format!("{}/api/custom-providers/{}", base, cid))
            .header(auth.0, auth.1)
            .json(&json!({"name":"OriginKu","prefix":"originku","base_url":up2,
                "api_key":"sk-baru","format":"openai","models":["m1"],
                "headers":{},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["key_replaced"], true);
        assert_eq!(v["enabled_accounts"], 1);
        let v: Value = c.post(format!("{}/api/pool/custom:{}/test-all", base, cid))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert_eq!(v["results"].as_array().unwrap().len(), 1, "tes semua: {}", v);
        assert_eq!(v["skipped_disabled"], 1);
        for (method,path) in [("PUT","/api/provider-config/openai"),("PUT","/api/provider-config/azure"),
                              ("POST","/api/providers/azure/key"),("GET","/api/providers")] {
            let req = match method { "PUT" => c.put(format!("{}{}",base,path)),
                "POST" => c.post(format!("{}{}",base,path)), _ => c.get(format!("{}{}",base,path)) };
            let r=req.header(auth.0,auth.1).json(&json!({})).send().await.unwrap();
            assert_eq!(r.status(),404,"{} {}",method,path);
        }
        for (model,path) in [
            ("black-forest-labs/flux-pro", "/v1/images/generations"),
            ("runwayml/gen4_image", "/v1/images/generations"),
            ("anthropic/claude-sonnet-4-5", "/v1/embeddings"),
        ] {
            let r = c.post(format!("{}{}", base, path)).header(auth.0, auth.1)
                .json(&json!({"model":model,"prompt":"x","input":"x"}))
                .send().await.unwrap();
            assert_eq!(r.status(), 404, "media lama {} harus 404", model);
        }
    }

    #[test]
    fn review2_unit_hardcap_header_pricing_media_bulk() {
        // Hardcap: estimasi output dikalikan n.
        let est = estimate_tokens(&json!({"model":"x/m","max_tokens":400,"n":3,
            "messages":[{"role":"user","content":"hai"}]}));
        assert!(est >= 1200 && est < 1400, "estimasi n tidak dikalikan: {}", est);
        for bad in [
            json!({"n":0}), json!({"n":-1}), json!({"n":1.5}),
            json!({"n":"3"}), json!({"n":129}),
            json!({"max_tokens":-5}), json!({"max_tokens":0}),
            json!({"max_tokens":"100"}), json!({"max_output_tokens":1.5}),
            json!({"max_completion_tokens":-1}),
            json!({"generationConfig":{"maxOutputTokens":-1}}),
        ] {
            assert!(validate_generation_params(&bad).is_err(),
                "params jahat lolos: {}", bad);
        }
        assert!(validate_generation_params(
            &json!({"n":2,"max_tokens":100})).is_ok());
        assert!(validate_generation_params(&json!({"n":null})).is_ok());

        // Header sensitif: session/private/credential/signature/
        // api_key underscore dan kawan-kawan.
        for h in ["X-Session-Id", "session", "Private-Key", "x-private",
                  "Credentials", "X-Credential", "X-Signature",
                  "api_key", "x_api_key", "Signing-Key", "X-CSRF-Token",
                  "Authorization", "Cookie"] {
            assert!(is_sensitive_header(h), "header {} tidak sensitif", h);
        }
        for h in ["X-Author", "Content-Type", "X-Request-Id"] {
            assert!(!is_sensitive_header(h), "header {} salah sensitif", h);
        }
        let red = redact_secrets(
            "session=rahasia123 private=rahasia123 credentials=rahasia123 \
             signature=rahasia123 api_key=rahasia123 x-session-id: rahasia123 \
             tokens=239/130 author=budi");
        assert!(!red.contains("rahasia123"), "redaksi bocor: {}", red);
        assert!(red.contains("tokens=239/130"), "tokens ikut teredaksi: {}", red);
        assert!(red.contains("author=budi"), "author ikut teredaksi: {}", red);

        // Pricing: prefix custom/bawaan -> custom:id/provider_id,
        // lookup entri lama, migrasi entri lama.
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE custom_providers(id INTEGER PRIMARY KEY, prefix TEXT);\
             CREATE TABLE pricing(provider TEXT, model TEXT, \
               input_usd_per_1m REAL, output_usd_per_1m REAL, \
               PRIMARY KEY(provider, model));\
             CREATE TABLE pricing_tombstones(provider TEXT, model TEXT, \
               deleted_at INTEGER, PRIMARY KEY(provider, model));\
             INSERT INTO custom_providers VALUES(7,'ku2');\
             INSERT INTO pricing VALUES('ku2','m1',1,2);\
             INSERT INTO pricing VALUES('ku2','scribe_v1',3,4);\
             INSERT INTO pricing_tombstones VALUES('ku2','lama',0);").unwrap();
        assert_eq!(normalize_pricing_provider_db(&conn, "ku2"), "custom:7");
        assert_eq!(normalize_pricing_provider_db(&conn, "KU2"), "custom:7");
        assert_eq!(normalize_pricing_provider_db(&conn, "custom:7"), "custom:7");
        let map = pricing_map(&conn);
        assert!(pricing_known(&map, "custom:7", "m1"), "lookup prefix custom gagal");
        assert!(pricing_known(&map, "custom:7", "scribe_v1"),
            "lookup prefix custom gagal");
        migrate_pricing_providers(&conn);
        let providers: Vec<String> = conn.prepare(
            "SELECT provider FROM pricing ORDER BY provider").unwrap()
            .query_map([], |r| r.get(0)).unwrap()
            .filter_map(|r| r.ok()).collect();
        assert_eq!(providers, vec!["custom:7".to_string(), "custom:7".to_string()],
            "migrasi pricing lama gagal: {:?}", providers);
        let tomb: String = conn.query_row(
            "SELECT provider FROM pricing_tombstones", [], |r| r.get(0)).unwrap();
        assert_eq!(tomb, "custom:7");

        let mk = |id: &str, format: &str, base: &str| mock_target(id, format, base, "m1");
        assert!(media_unsupported_reason(
            &mk("custom:1", "gemini", "https://api.contoh.com/v1beta/models"),
            "images/generations").is_some());
        assert!(media_unsupported_reason(
            &mk("custom:1", "gemini", "https://api.contoh.com/v1beta/models"),
            "embeddings").is_none());
        assert!(media_unsupported_reason(
            &mk("custom:1", "openai", "https://api.contoh.com/v1"),
            "search").is_none());
        assert_eq!(media_url(&mk("custom:1", "openai", "https://api.contoh.com/v1"), "search"),
            "https://api.contoh.com/v1/search");
        let gem = mk("custom:2", "gemini",
            "https://generativelanguage.googleapis.com/v1beta/models");
        let mut gem = gem; gem.model = "gemini-embedding-001".into();
        let (url, body) = gemini_embedding_request(
            &gem, &json!({"input":["satu","dua"]})).unwrap();
        assert_eq!(url, "https://generativelanguage.googleapis.com/v1beta/models/gemini-embedding-001:batchEmbedContents");
        assert_eq!(body["requests"][1]["content"]["parts"][0]["text"], "dua");
        assert!(gemini_embedding_request(&gem, &json!({"input":[1,2]})).is_err());
        let out = gemini_embedding_response(
            &json!({"embeddings":[{"values":[0.1,0.2]}]}), "gemini-embedding-001")
            .unwrap();
        assert_eq!(out["data"][0]["embedding"][1], 0.2);

        // Bulk: Bearer saja dan label panjang gagal per entri.
        let long_label = "x".repeat(121);
        let entries = parse_bulk_entries(&format!(
            "Bearer\nLabel|Bearer\n{}|sk-panjang\nsk-bagus", long_label));
        assert_eq!(entries.len(), 4);
        assert!(entries[0].error.is_some(), "Bearer saja lolos");
        assert!(entries[1].error.is_some(), "label|Bearer lolos");
        assert!(entries[2].error.is_some(), "label panjang lolos");
        assert!(entries[3].error.is_none() && entries[3].key == "sk-bagus");
    }

    #[tokio::test]
    async fn review2_gateway_media_pricing_combo_webfetch() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions", post(move |Json(b): Json<Value>| {
                let seen = seen2.clone();
                async move {
                    seen.lock().unwrap().push(format!("chat:{}:n={}",
                        b["model"].as_str().unwrap_or(""),
                        b["n"].as_i64().unwrap_or(1)));
                    Json(json!({"id":"x","model":b["model"],
                        "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                        "usage":{"prompt_tokens":1,"completion_tokens":1}}))
                }
            }))
            .route("/v1/images/generations", post(|Json(b): Json<Value>| async move {
                Json(json!({"data":[{"url":"http://x/y.png"}],"n":b["n"]}))
            }))
            .route("/v1/audio/voices", get(|| async move {
                Json(json!({"voices":[{"id":"v1"}]}))
            }))
            .route("/v1/audio/transcriptions",
                post(|body: axum::body::Bytes| async move {
                    let text = String::from_utf8_lossy(&body).into_owned();
                    Json(json!({"text":"halo","form":text}))
                }))
            .route("/v1beta/models/:model_action",
                post(|Path(ma): Path<String>, headers: HeaderMap,
                      Json(b): Json<Value>| async move {
                    Json(json!({"embeddings":[{"values":[0.5,0.6]}],
                        "action":ma,
                        "authed":headers.contains_key("x-goog-api-key"),
                        "req":b}))
                }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let up = format!("{}/v1", host);
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("review2");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.post(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Gw2","prefix":"gw2","base_url":up,
                "api_key":"sk-gw2","format":"openai",
                "models":["m1","whisper-1"],
                "headers":{"X-Session-Id":"sesi-rahasia","api_key":"header-rahasia"},
                "enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        let cid = v["id"].as_i64().unwrap();
        // Header sensitif baru teredaksi di list.
        let text = c.get(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1).send().await.unwrap().text().await.unwrap();
        assert!(!text.contains("sesi-rahasia") && !text.contains("header-rahasia"),
            "header sensitif bocor: {}", text);
        // Combo tidak menimpa prefix/model.
        for name in ["m1", "gw2", "whisper-1"] {
            let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
                .json(&json!({"name":name,"members":["gw2/m1"],"strategy":"fallback"}))
                .send().await.unwrap();
            assert_eq!(r.status(), 400, "combo {} menimpa prefix/model lolos", name);
        }
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combo-stt2","members":["gw2/whisper-1"],
                "strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        // Combo transkripsi multipart jalan, model diganti member.
        let boundary = "----review2boundary";
        let form = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncombo-stt2\r\n\
             --{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\nRIFFdata\r\n--{b}--\r\n", b = boundary);
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header(auth.0, auth.1)
            .header("Content-Type", format!("multipart/form-data; boundary={}", boundary))
            .body(form).send().await.unwrap();
        assert_eq!(r.status(), 200, "combo transkripsi gagal");
        let v: Value = r.json().await.unwrap();
        assert!(v["form"].as_str().unwrap().contains("whisper-1"),
            "model member tidak diteruskan: {}", v);
        // Hardcap n + params tidak valid semua jalur chat/media.
        let v: Value = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"cap2","limit_tokens":1000,"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_cap = v["api_key"].as_str().unwrap().to_string();
        let before = seen.lock().unwrap().len();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw_cap))
            .json(&json!({"model":"gw2/m1","max_tokens":400,"n":3,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "hardcap n tidak dikalikan");
        assert_eq!(seen.lock().unwrap().len(), before);
        for bad in [json!({"model":"gw2/m1","n":0,"messages":[]}),
                    json!({"model":"gw2/m1","n":-2,"messages":[]}),
                    json!({"model":"gw2/m1","max_tokens":-5,"messages":[]}),
                    json!({"model":"gw2/m1","max_tokens":"10","messages":[]})] {
            let r = c.post(format!("{}/v1/chat/completions", base))
                .header(auth.0, auth.1).json(&bad).send().await.unwrap();
            assert_eq!(r.status(), 400, "params jahat lolos: {}", bad);
        }
        let r = c.post(format!("{}/v1/responses", base)).header(auth.0, auth.1)
            .json(&json!({"model":"gw2/m1","max_output_tokens":-1,"input":"hai"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "responses max negatif lolos");
        let r = c.post(format!("{}/v1/messages", base)).header(auth.0, auth.1)
            .json(&json!({"model":"gw2/m1","max_tokens":-1,"messages":[]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "messages max negatif lolos");
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", format!("Bearer {}", gw_cap))
            .json(&json!({"model":"gw2/m1","prompt":"x","n":2}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "hardcap media n tidak dikalikan");
        let r = c.post(format!("{}/v1/images/generations", base))
            .header(auth.0, auth.1)
            .json(&json!({"model":"gw2/m1","prompt":"x","n":0}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "media n=0 lolos");
        // allowed_providers custom:id + voices provider saja.
        let v: Value = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"customid",
                "allowed_providers":[format!("custom:{}", cid)],"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_custom = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", gw_custom))
            .json(&json!({"model":"gw2/m1",
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "allowed_providers custom:id tidak dikenali");
        let r = c.get(format!("{}/v1/audio/voices?provider=gw2", base))
            .header("Authorization", format!("Bearer {}", gw_custom))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "voices provider saja gagal");
        let v: Value = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"voices-ok","allowed_models":["gw2/*"],
                "period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_voices = v["api_key"].as_str().unwrap().to_string();
        let r = c.get(format!("{}/v1/audio/voices?provider=gw2", base))
            .header("Authorization", format!("Bearer {}", gw_voices))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "voices allowed_models gw2/* ditolak");
        let v: Value = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"voices-no","allowed_models":["lain/*"],
                "period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_no = v["api_key"].as_str().unwrap().to_string();
        let r = c.get(format!("{}/v1/audio/voices?provider=gw2", base))
            .header("Authorization", format!("Bearer {}", gw_no))
            .send().await.unwrap();
        assert_eq!(r.status(), 403, "voices restriksi bocor");
        // Web fetch: restriksi dan limit gateway berlaku.
        let r = c.post(format!("{}/v1/web/fetch", base))
            .header("Authorization", format!("Bearer {}", gw_no))
            .json(&json!({"url":"https://example.com/"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 403, "web fetch restriksi bocor");
        let v: Value = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"fetch-cap","limit_tokens":100,"period":"total"}))
            .send().await.unwrap().json().await.unwrap();
        let gw_fetch = v["api_key"].as_str().unwrap().to_string();
        let r = c.post(format!("{}/v1/web/fetch", base))
            .header("Authorization", format!("Bearer {}", gw_fetch))
            .json(&json!({"url":"https://example.com/","max_chars":20000}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "web fetch limit bocor");
        // Pricing simpan prefix -> kanonis.
        c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[
                {"provider":"gw2","model":"m1","input_usd_per_1m":1.0,"output_usd_per_1m":2.0},
                {"provider":"el","model":"scribe_v1","input_usd_per_1m":3.0,"output_usd_per_1m":4.0}]}))
            .send().await.unwrap();
        let v: Value = c.get(format!("{}/api/usage/analytics", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let pricing = v["pricing"].as_array().unwrap();
        assert!(pricing.iter().any(|p| p["provider"] == format!("custom:{}", cid)
            && p["model"] == "m1"), "pricing custom prefix tidak dinormalisasi: {}", v);
        assert!(pricing.iter().any(|p| p["provider"] == "el"
            && p["model"] == "scribe_v1"), "pricing nama asing berubah: {}", v);
        // Media lama 404 sebelum kredensial.
        for (owner, model, path, body) in [
            ("assemblyai", "assemblyai/universal-2", "/v1/audio/transcriptions",
             json!({"model":"assemblyai/universal-2"})),
            ("deepgram", "deepgram/nova-3", "/v1/audio/transcriptions",
             json!({"model":"deepgram/nova-3"})),
            ("nanobanana", "nanobanana/nanobanana-flash", "/v1/images/generations",
             json!({"model":"nanobanana/nanobanana-flash","prompt":"x"})),
            ("glm", "glm/glm-5.4", "/v1/search",
             json!({"model":"glm/glm-5.4","query":"x"})),
            ("deepseek", "deepseek/deepseek-chat", "/v1/embeddings",
             json!({"model":"deepseek/deepseek-chat","input":"x"})),
            ("openai", "openai/gpt-5.5", "/v1/search",
             json!({"model":"openai/gpt-5.5","query":"x"})),
        ] {
            let r = c.post(format!("{}/api/providers/{}/key", base, owner))
                .header(auth.0, auth.1)
                .json(&json!({"api_key":"sk-media2"})).send().await.unwrap();
            assert_eq!(r.status(), 404);
            let r = c.post(format!("{}{}", base, path)).header(auth.0, auth.1)
                .json(&body).send().await.unwrap();
            assert_eq!(r.status(), 404, "media lama {} {} harus 404", owner, path);
            let _ = model;
        }
        let r = c.post(format!("{}/v1/search", base)).header(auth.0, auth.1)
            .json(&json!({"model":"gpse/","query":"halo"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 404, "prefix media lama harus 404");
        // Adapter Gemini embeddings lewat custom format gemini.
        let v: Value = c.post(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"CustGem","prefix":"custgem",
                "base_url":format!("{}/v1beta/models", host),
                "api_key":"sk-gem","format":"gemini",
                "models":["gemini-embedding-001"],"headers":{},"enabled":true}))
            .send().await.unwrap().json().await.unwrap();
        assert!(v["id"].as_i64().is_some(), "custom gemini gagal: {}", v);
        let r = c.post(format!("{}/v1/embeddings", base)).header(auth.0, auth.1)
            .json(&json!({"model":"custgem/gemini-embedding-001",
                "input":["satu","dua"]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "gemini embeddings adapter gagal");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["data"][0]["embedding"][0], 0.5, "bentuk OpenAI salah: {}", v);
        // Strip header sensitif nilai lama saat origin berubah.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up2 = format!("http://{}/v1", listener2.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener2, Router::new()).await.unwrap()
        });
        c.put(format!("{}/api/custom-providers/{}", base, cid))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Gw2","prefix":"gw2","base_url":up2,
                "api_key":"","format":"openai","models":["m1","whisper-1"],
                "headers":{"X-Session-Id":"sesi-rahasia","api_key":"header-rahasia"},
                "enabled":true}))
            .send().await.unwrap();
        let stored: String = { let conn = lock_db(&st);
            conn.query_row("SELECT headers FROM custom_providers WHERE id=?1",
                params![cid], |r| r.get(0)).unwrap() };
        assert!(!stored.contains("sesi-rahasia")
            && !stored.contains("header-rahasia"),
            "header sensitif lama ikut ke origin baru: {}", stored);
    }

    #[test]
    fn review3_unit_hardcap_limit_header_pricing_label_auth() {
        // T1: semua choices dihitung, floor reservasi, usage
        // dilaporkan terdeteksi per format.
        let completion = json!({"choices":[
            {"message":{"content":"satu dua tiga empat"}},
            {"message":{"content":"lima enam tujuh delapan",
                        "tool_calls":[{"function":{"name":"f","arguments":"{\"x\":1}"}}]}},
            {"text":"sembilan sepuluh"}]});
        assert!(estimate_completion_tokens(&completion) >= 3);
        assert_eq!(floor_usage_to_reservation(10, 5, 100), (10, 90));
        assert_eq!(floor_usage_to_reservation(60, 60, 100), (60, 60));
        assert!(!upstream_usage_reported(&json!({"choices":[]})));
        assert!(upstream_usage_reported(&json!({"usage":{"total_tokens":3}})));
        assert!(upstream_usage_reported(
            &json!({"usageMetadata":{"totalTokenCount":3}})));
        assert!(upstream_usage_reported(
            &json!({"prompt_eval_count":2,"eval_count":1})));
        // Aggregate SSE multi-choice tanpa usage: usage tidak
        // dikarang, semua choices utuh.
        let sse = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"halo \"}},{\"index\":1,\"delta\":{\"content\":\"dunia \"}}]}\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"satu\"},\"finish_reason\":\"stop\"},{\"index\":1,\"delta\":{\"content\":\"dua\"},\"finish_reason\":\"length\"}]}\n",
            "data: [DONE]\n");
        let agg = aggregate_sse(sse, "m").unwrap();
        assert_eq!(agg["choices"].as_array().unwrap().len(), 2);
        assert_eq!(agg["choices"][0]["message"]["content"], "halo satu");
        assert_eq!(agg["choices"][1]["message"]["content"], "dunia dua");
        assert_eq!(agg["choices"][1]["finish_reason"], "length");
        assert!(agg.get("usage").is_none(), "usage dikarang: {}", agg);
        // T2: semua alias batas output, konflik = terkecil.
        for body in [
            json!({"max_tokens":11}), json!({"max_completion_tokens":11}),
            json!({"max_output_tokens":11}), json!({"maxOutputTokens":11}),
            json!({"num_predict":11}),
            json!({"generationConfig":{"maxOutputTokens":11}}),
            json!({"generation_config":{"max_output_tokens":11}}),
            json!({"options":{"num_predict":11}}),
            json!({"inferenceConfig":{"maxTokens":11}}),
        ] {
            assert_eq!(translate::client_output_limit(&body), Some(11), "{}", body);
            assert!(validate_generation_params(&body).is_ok(), "{}", body);
        }
        assert_eq!(translate::client_output_limit(
            &json!({"max_tokens":100,"num_predict":7})), Some(7));
        for bad in [json!({"num_predict":0}), json!({"num_predict":-1}),
                    json!({"generationConfig":{"maxOutputTokens":"x"}}),
                    json!({"options":{"num_predict":1.5}}),
                    json!({"inferenceConfig":{"maxTokens":2000000}})] {
            assert!(validate_generation_params(&bad).is_err(), "{}", bad);
        }
        let mut norm = json!({"model":"m","max_tokens":100,"num_predict":7,
            "generationConfig":{"maxOutputTokens":50,"temperature":0.5}});
        normalize_output_limit(&mut norm);
        assert_eq!(norm["max_tokens"], 7);
        assert!(norm.get("num_predict").is_none());
        assert!(norm["generationConfig"].get("maxOutputTokens").is_none());
        assert_eq!(norm["generationConfig"]["temperature"], 0.5);
        // Format tujuan menerima batas dari alias mana pun.
        let msgs = json!({"model":"m","max_output_tokens":55,
            "messages":[{"role":"user","content":"hai"}]});
        let (_, b) = upstream_request(
            &mock_target("anthropic", "anthropic", "https://x.test", "m"), &msgs);
        assert_eq!(b["max_tokens"], 55, "anthropic: {}", b);
        let (_, b) = upstream_request(
            &mock_target("gemini", "gemini", "https://x.test/v1beta/models", "m"),
            &json!({"model":"m","num_predict":44,"n":2,
                    "messages":[{"role":"user","content":"hai"}]}));
        assert_eq!(b["generationConfig"]["maxOutputTokens"], 44, "gemini: {}", b);
        assert_eq!(b["generationConfig"]["candidateCount"], 2);
        let (_, b) = upstream_request(
            &mock_target("ollama", "ollama", "https://x.test", "m"),
            &json!({"model":"m","generationConfig":{"maxOutputTokens":66},
                    "messages":[{"role":"user","content":"hai"}]}));
        assert_eq!(b["options"]["num_predict"], 66, "ollama: {}", b);
        let (_, b) = upstream_request(
            &mock_target("openai", "openai", "https://x.test/v1/responses", "m"),
            &json!({"model":"m","num_predict":88,
                    "messages":[{"role":"user","content":"hai"}]}));
        assert_eq!(b["max_output_tokens"], 88, "responses: {}", b);
        // T3: segmen key + compound sensitif, yang mirip tidak.
        for h in ["Key", "X-Key", "my-key", "X-AccessKey", "X-SecretKey",
                  "X-AppSecret", "X-ApiSecret", "ClientSecret",
                  "accesskey", "secretkey", "appsecret", "X-Passcode"] {
            assert!(is_sensitive_header(h), "{} harus sensitif", h);
        }
        for h in ["Keyboard", "X-Author", "Content-Type", "X-Request-Id"] {
            assert!(!is_sensitive_header(h), "{} tidak sensitif", h);
        }
        let red = redact_secrets(
            "accesskey=rahasia123456 appsecret: rahasia123456 x-key: rahasia1234567890 key=openrouter");
        assert!(!red.contains("rahasia123456"), "redaksi: {}", red);
        assert!(red.contains("key=openrouter"), "redaksi berlebihan: {}", red);
        // R3: Bearer case/tab + nama header valid.
        let mut hm = HeaderMap::new();
        hm.insert("authorization", "BEARER\tsk-abc".parse().unwrap());
        assert_eq!(given_key(&hm).as_deref(), Some("sk-abc"));
        let mut hm = HeaderMap::new();
        hm.insert("authorization", "BeArEr  sk-def".parse().unwrap());
        assert_eq!(given_key(&hm).as_deref(), Some("sk-def"));
        assert!(valid_header_name("X-Custom_Header.1"));
        for bad in ["", "X Foo", "X:Foo", "X-Fooé"] {
            assert!(!valid_header_name(bad), "{:?}", bad);
        }
        // R1 label.
        assert_eq!(validate_pool_label("  Label  ").unwrap(), "Label");
        assert!(validate_pool_label("").is_err());
        assert!(validate_pool_label(&"x".repeat(121)).is_err());
        assert!(validate_pool_label("a\u{202e}b").is_err());
        // S1 normalisasi pricing alias.
        let db = tmp_db("review3-pricing-unit");
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,format,models,headers,enabled) VALUES('C','CustKu','https://x.test/v1','openai','[]','{}',1)", []).unwrap();
        }
        let cid = { let conn = lock_db(&st);
            conn.query_row("SELECT id FROM custom_providers WHERE prefix='CustKu'",
                [], |r| r.get::<_, i64>(0)).unwrap() };
        for alias in [format!("CUSTOM:0{}", cid), format!("Custom:{}", cid),
                      "custku".to_string(), "CUSTKU".to_string()] {
            assert_eq!(normalize_pricing_provider_db(&lock_db(&st), &alias),
                       format!("custom:{}", cid), "alias {}", alias);
        }
        assert_eq!(normalize_pricing_provider_db(&lock_db(&st), "OpenRouter"), "openrouter");
        assert_eq!(normalize_pricing_provider_db(&lock_db(&st), "custom:01"), "custom:1");
    }

    #[tokio::test]
    async fn review3_gateway_hardcap_restriction_models_collision() {
        use axum::routing::{get, post};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(
            Vec::<(String, Value)>::new()));
        let seen_chat = seen.clone();
        let seen_img = seen.clone();
        let seen_anth = seen.clone();
        let seen_oll = seen.clone();
        let seen_gem = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions", post(move |Json(b): Json<Value>| {
                let seen = seen_chat.clone();
                async move {
                    seen.lock().unwrap().push(("chat".into(), b.clone()));
                    let model = b["model"].as_str().unwrap_or("m1").to_string();
                    if model == "m2" {
                        return Json(json!({"id":"c","object":"chat.completion",
                            "model":model,"choices":[{"index":0,
                            "message":{"role":"assistant","content":"ok"},
                            "finish_reason":"stop"}],
                            "usage":{"prompt_tokens":2,"completion_tokens":1,
                                     "total_tokens":3}}));
                    }
                    Json(json!({"id":"c","object":"chat.completion","model":model,
                        "choices":[
                            {"index":0,"message":{"role":"assistant","content":"satu"},"finish_reason":"stop"},
                            {"index":1,"message":{"role":"assistant","content":"dua"},"finish_reason":"stop"},
                            {"index":2,"message":{"role":"assistant","content":"tiga"},"finish_reason":"stop"}]}))
                }
            }))
            .route("/v1/images/generations", post(move |Json(b): Json<Value>| {
                let seen = seen_img.clone();
                async move {
                    seen.lock().unwrap().push(("images".into(), b));
                    Json(json!({"data":[{"url":"https://x.test/a.png"},
                                        {"url":"https://x.test/b.png"}]}))
                }
            }))
            .route("/v1/audio/transcriptions", post(|| async {
                Json(json!({"text":"halo dunia"}))
            }))
            .route("/v1/audio/voices", get(|| async {
                Json(json!({"voices":[{"id":"v1","name":"Suara"}]}))
            }))
            .route("/v1/search", post(|| async {
                Json(json!({"results":[{"title":"Hasil","url":"https://x.test"}]}))
            }))
            .route("/anthropic/v1/messages", post(move |Json(b): Json<Value>| {
                let seen = seen_anth.clone();
                async move {
                    seen.lock().unwrap().push(("anthropic".into(), b));
                    Json(json!({"id":"msg","type":"message","role":"assistant",
                        "model":"m1","content":[{"type":"text","text":"ok"}],
                        "stop_reason":"end_turn"}))
                }
            }))
            .route("/ollama/api/chat", post(move |Json(b): Json<Value>| {
                let seen = seen_oll.clone();
                async move {
                    seen.lock().unwrap().push(("ollama".into(), b));
                    Json(json!({"model":"m1","message":{"role":"assistant",
                        "content":"ok"},"done":true}))
                }
            }))
            .route("/v1beta/models/*rest", post(move |Json(b): Json<Value>| {
                let seen = seen_gem.clone();
                async move {
                    seen.lock().unwrap().push(("gemini".into(), b));
                    Json(json!({"candidates":[
                        {"content":{"role":"model","parts":[{"text":"satu"}]},
                         "finishReason":"STOP"},
                        {"content":{"role":"model","parts":[{"text":"dua"}]},
                         "finishReason":"STOP"}]}))
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("review3-int");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // R3 auth Bearer case/tab.
        let r = c.get(format!("{}/api/status", base))
            .header("Authorization", "BEARER\tsk-test-local")
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "Bearer tab/case ditolak");
        let add_custom = |name: &str, prefix: &str, base_url: String,
                          format: &str, models: Value, headers: Value| {
            let (c, base) = (c.clone(), base.clone());
            let (name, prefix, format) =
                (name.to_string(), prefix.to_string(), format.to_string());
            async move {
                let r = c.post(format!("{}/api/custom-providers", base))
                    .header(auth.0, auth.1)
                    .json(&json!({"name":name,"prefix":prefix,
                        "base_url":base_url,"api_key":"","format":format,
                        "models":models,"headers":headers,"enabled":true}))
                    .send().await.unwrap();
                let status = r.status().as_u16();
                let v: Value = r.json().await.unwrap_or(json!({}));
                (status, v)
            }
        };
        let (status, v) = add_custom("Cust", "cust", format!("{}/v1", up),
            "openai", json!(["m1", "m2"]), json!({})).await;
        assert_eq!(status, 200, "custom cust: {}", v);
        let cid = v["id"].as_i64().unwrap();
        let (status, v) = add_custom("Bebas", "bebas", format!("{}/v1", up),
            "openai", json!([]), json!({})).await;
        assert_eq!(status, 200, "custom bebas: {}", v);
        let (status, _) = add_custom("Anth", "anth", format!("{}/anthropic", up),
            "anthropic", json!(["m1"]), json!({})).await;
        assert_eq!(status, 200);
        let (status, _) = add_custom("Oll", "oll", format!("{}/ollama", up),
            "ollama", json!(["m1"]), json!({})).await;
        assert_eq!(status, 200);
        let (status, _) = add_custom("Gem", "gem", format!("{}/v1beta/models", up),
            "gemini", json!(["m1"]), json!({})).await;
        assert_eq!(status, 200);
        // S2 collision: combo, model, custom lain, header invalid.
        let r = c.post(format!("{}/api/combos", base)).header(auth.0, auth.1)
            .json(&json!({"name":"combo3","members":["cust/m1"]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "combo3 gagal");
        for prefix in ["combo3", "m1", "cust", "COMBO3"] {
            let (status, v) = add_custom("Tabrak", prefix,
                format!("{}/v1", up), "openai", json!([]), json!({})).await;
            assert_eq!(status, 400, "prefix {} harus tabrakan: {}", prefix, v);
        }
        let (status, _) = add_custom("Hdr", "hdrx", format!("{}/v1", up),
            "openai", json!([]), json!({"X Foo": "x"})).await;
        assert_eq!(status, 400, "nama header invalid diterima");
        // T3 header compound: list teredaksi, origin berubah ter-strip.
        let (status, v) = add_custom("Hdr2", "hdr2", format!("{}/v1", up),
            "openai", json!(["m1"]),
            json!({"X-AccessKey":"rahasia-access","X-AppSecret":"rahasia-app",
                   "X-Key":"rahasia-key"})).await;
        assert_eq!(status, 200, "hdr2: {}", v);
        let hdr2_id = v["id"].as_i64().unwrap();
        let v: Value = c.get(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let text = v.to_string();
        assert!(!text.contains("rahasia-access") && !text.contains("rahasia-app")
            && !text.contains("rahasia-key"), "header compound bocor: {}", text);
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up2 = format!("http://{}/v1", listener2.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener2, Router::new()).await.unwrap() });
        let r = c.put(format!("{}/api/custom-providers/{}", base, hdr2_id))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Hdr2","prefix":"hdr2","base_url":up2,
                "api_key":"","format":"openai","models":["m1"],
                "headers":{"X-AccessKey":"rahasia-access",
                           "X-AppSecret":"rahasia-app","X-Key":"rahasia-key"},
                "enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let stored: String = { let conn = lock_db(&st);
            conn.query_row("SELECT headers FROM custom_providers WHERE id=?1",
                params![hdr2_id], |r| r.get(0)).unwrap() };
        assert!(!stored.contains("rahasia"), "strip origin: {}", stored);
        // Gateway key untuk hardcap + restriction.
        let mk_gw = |name: &str, allowed_models: Value, allowed_providers: Value| {
            let (c, base) = (c.clone(), base.clone());
            let name = name.to_string();
            async move {
                let r = c.post(format!("{}/api/gateway-keys", base))
                    .header(auth.0, auth.1)
                    .json(&json!({"name":name,"limit_tokens":1000000,
                        "allowed_models":allowed_models,
                        "allowed_providers":allowed_providers}))
                    .send().await.unwrap();
                assert_eq!(r.status(), 200);
                let v: Value = r.json().await.unwrap();
                (v["id"].as_i64().unwrap(),
                 v["api_key"].as_str().unwrap().to_string())
            }
        };
        let (gw_id, gw_key) = mk_gw("gw3", json!([]), json!([])).await;
        let gw_auth = format!("Bearer {}", gw_key);
        let usage_total = |st: &Shared, id: i64| -> i64 {
            let conn = lock_db(st);
            conn.query_row("SELECT COALESCE(SUM(tokens_in+tokens_out),0) \
                            FROM usage WHERE gateway_key_id=?1",
                params![id], |r| r.get(0)).unwrap()
        };
        // T1 chat n=3 tanpa usage: tercatat >= reservasi (300 output).
        let before = usage_total(&st, gw_id);
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", &gw_auth)
            .json(&json!({"model":"cust/m1","n":3,"max_output_tokens":100,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["choices"].as_array().unwrap().len(), 3);
        assert!(usage_total(&st, gw_id) - before >= 300,
            "chat n>1 tanpa usage mengecil: {}", usage_total(&st, gw_id) - before);
        // Usage dilaporkan kecil tetap kecil.
        let before = usage_total(&st, gw_id);
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", &gw_auth)
            .json(&json!({"model":"cust/m2","max_tokens":100,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(usage_total(&st, gw_id) - before, 3,
            "usage dilaporkan ikut di-floor");
        // T1 media images n=2 + transkripsi multipart tanpa usage.
        let before = usage_total(&st, gw_id);
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", &gw_auth)
            .json(&json!({"model":"cust/m1","prompt":"kucing","n":2}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "images gagal");
        assert!(usage_total(&st, gw_id) - before >= 16384,
            "media n>1 mengecil: {}", usage_total(&st, gw_id) - before);
        let before = usage_total(&st, gw_id);
        let boundary = "----review3boundary";
        let mut mp: Vec<u8> = Vec::new();
        mp.extend_from_slice(format!(
            "--{0}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncust/m1\r\n\
             --{0}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n", boundary).as_bytes());
        mp.extend_from_slice(&[1u8; 64]);
        mp.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header("Authorization", &gw_auth)
            .header("Content-Type",
                    format!("multipart/form-data; boundary={}", boundary))
            .body(mp).send().await.unwrap();
        assert_eq!(r.status(), 200, "transkripsi gagal");
        assert!(usage_total(&st, gw_id) - before >= 8192,
            "transkripsi mengecil: {}", usage_total(&st, gw_id) - before);
        // T2 format anthropic/ollama/gemini + compact.
        for (model, alias) in [("anth/m1", json!({"max_output_tokens":55})),
                               ("oll/m1", json!({"generationConfig":{"maxOutputTokens":66}})),
                               ("gem/m1", json!({"max_completion_tokens":44,"n":2}))] {
            let mut body = json!({"model":model,
                "messages":[{"role":"user","content":"hai"}]});
            for (k, val) in alias.as_object().unwrap() { body[k] = val.clone(); }
            let r = c.post(format!("{}/v1/chat/completions", base))
                .header(auth.0, auth.1).json(&body).send().await.unwrap();
            assert_eq!(r.status(), 200, "{} gagal", model);
            if model == "gem/m1" {
                let v: Value = r.json().await.unwrap();
                assert_eq!(v["choices"].as_array().unwrap().len(), 2,
                    "gemini candidates hilang: {}", v);
            }
        }
        let r = c.post(format!("{}/v1/responses/compact", base))
            .header(auth.0, auth.1)
            .json(&json!({"model":"cust/m1","max_output_tokens":77,
                "input":"ringkas ini"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "compact gagal");
        {
            let seen = seen.lock().unwrap();
            let find = |kind: &str| seen.iter().rev()
                .find(|(k, _)| k == kind).map(|(_, b)| b.clone()).unwrap();
            assert_eq!(find("anthropic")["max_tokens"], 55);
            assert_eq!(find("ollama")["options"]["num_predict"], 66);
            assert_eq!(find("gemini")["generationConfig"]["maxOutputTokens"], 44);
            assert_eq!(find("gemini")["generationConfig"]["candidateCount"], 2);
            assert_eq!(find("chat")["max_tokens"], 77, "compact limit hilang");
        }
        // S4 restriction operasi provider.
        let (_, k_spesifik) = mk_gw("spesifik", json!(["cust/m1"]), json!([])).await;
        let (_, k_wild) = mk_gw("wild", json!(["cust/*"]), json!([])).await;
        let (_, k_prov) = mk_gw("prov", json!([]),
            json!([format!("custom:{}", cid)])).await;
        for (key, want, label) in [(&k_spesifik, 403, "spesifik voices"),
                                   (&k_wild, 200, "wild voices"),
                                   (&k_prov, 200, "provider voices")] {
            let r = c.get(format!("{}/v1/audio/voices?provider=cust", base))
                .header("Authorization", format!("Bearer {}", key))
                .send().await.unwrap();
            assert_eq!(r.status().as_u16(), want, "{}", label);
        }
        for (key, want, label) in [(&k_spesifik, 403, "spesifik search"),
                                   (&k_wild, 200, "wild search")] {
            let r = c.post(format!("{}/v1/search", base))
                .header("Authorization", format!("Bearer {}", key))
                .json(&json!({"model":"cust","query":"halo"}))
                .send().await.unwrap();
            assert_eq!(r.status().as_u16(), want, "{}", label);
        }
        // S5 models passthrough/custom.
        let v: Value = c.get(format!("{}/v1/models", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        assert!(v["passthrough_providers"].as_array().unwrap().iter()
            .any(|p| p["prefix"] == "bebas"),
            "custom tanpa model tidak tampil: {}", v);
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header(auth.0, auth.1)
            .json(&json!({"model":"bebas/model-apa",
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "chat bebas gagal");
        let r = c.get(format!("{}/v1/models/bebas%2Fmodel-apa", base))
            .header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 200, "models bebas 404");
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["passthrough"], true);
        let r = c.get(format!("{}/v1/models/cust%2Fmodel-asing", base))
            .header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 404, "custom berdaftar model asing lolos");
        // S3 pool add Bearer diterima sekali, duplikat tidak dobel.
        let owner3 = format!("custom:{}", cid);
        let r = c.post(format!("{}/api/pool/{}/keys", base, owner3))
            .header(auth.0, auth.1)
            .json(&json!({"api_key":concat!("Bearer ","sk-dup-review3")})).send().await.unwrap();
        assert_eq!(r.status(), 200, "Bearer ditolak");
        let r = c.post(format!("{}/api/pool/{}/keys", base, owner3))
            .header(auth.0, auth.1)
            .json(&json!({"api_key":"sk-dup-review3"})).send().await.unwrap();
        assert_eq!(r.status(), 400, "duplikat harus ditolak");
        let n_dup: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT COUNT(*) FROM pool_keys WHERE owner=?1 AND api_key='sk-dup-review3'",
                params![owner3], |r| r.get(0)).unwrap() };
        assert_eq!(n_dup, 1, "key duplikat dobel");
        let r = c.post(format!("{}/api/pool/{}/keys", base, owner3))
            .header(auth.0, auth.1)
            .json(&json!({"api_key":"Bearer"})).send().await.unwrap();
        assert_eq!(r.status(), 400, "Bearer kosong bukan 400");
        let r = c.get(format!("{}/v1/models/openai%2Fmodel-asing-review3", base))
            .header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 404, "prefix lama masih dikenal");
        let key_id: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT id FROM pool_keys WHERE owner=?1 AND api_key='sk-dup-review3'",
                params![owner3], |r| r.get(0)).unwrap() };
        for label in ["".to_string(), "x".repeat(121)] {
            let r = c.put(format!("{}/api/pool/keys/{}", base, key_id))
                .header(auth.0, auth.1).json(&json!({"label":label}))
                .send().await.unwrap();
            assert_eq!(r.status(), 400, "label invalid diterima");
        }
        let r = c.put(format!("{}/api/pool/keys/{}", base, key_id))
            .header(auth.0, auth.1).json(&json!({"label":"Label Baru"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "label valid ditolak");
        let bulk_text = (0..501).map(|i| format!("sk-bulk-{}", i))
            .collect::<Vec<_>>().join("\n");
        let r = c.post(format!("{}/api/pool/{}/keys/bulk", base, owner3))
            .header(auth.0, auth.1).json(&json!({"text":bulk_text}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "bulk 501 diterima");
        let n_bulk: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT COUNT(*) FROM pool_keys WHERE api_key LIKE 'sk-bulk-%'",
                [], |r| r.get(0)).unwrap() };
        assert_eq!(n_bulk, 0, "bulk parsial tersimpan");
        // S1 pricing alias simpan/hapus kanonis.
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[{"provider":format!("CUSTOM:0{}", cid),
                "model":"m1","input_usd_per_1m":1.0,"output_usd_per_1m":2.0}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "pricing alias gagal");
        let rows: Vec<String> = { let conn = lock_db(&st);
            let mut stmt = conn.prepare(
                "SELECT provider FROM pricing WHERE model='m1'").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0)).unwrap()
                .filter_map(|r| r.ok()).collect() };
        assert_eq!(rows, vec![format!("custom:{}", cid)],
            "pricing tidak kanonis: {:?}", rows);
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[],"delete_items":[
                {"provider":"CUST","model":"m1"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "hapus pricing alias gagal");
        let n: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT COUNT(*) FROM pricing WHERE model='m1'",
                [], |r| r.get(0)).unwrap() };
        assert_eq!(n, 0, "pricing alias tidak terhapus");
        for body in [json!({"items":[{"provider":"openai","model":"m",
                            "input_usd_per_1m":2000000.0,"output_usd_per_1m":1.0}]}),
                     json!({"items":[],"idr_rate":0}),
                     json!({"items":[],"idr_rate":20000000})] {
            let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
                .json(&body).send().await.unwrap();
            assert_eq!(r.status(), 400, "pricing/idr invalid diterima: {}", body);
        }
    }
    #[tokio::test]
    async fn review3_locked_guard_pricing_settings() {
        let db = tmp_db("review3-locked");
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            kv_set(&conn, "encryption_mode", "argon2id-chacha20poly1305-v1");
        }
        let base = spawn(st).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[]})).send().await.unwrap();
        assert_eq!(r.status(), 423, "pricing locked lolos");
        let r = c.put(format!("{}/api/settings", base)).header(auth.0, auth.1)
            .json(&json!({})).send().await.unwrap();
        assert_eq!(r.status(), 423, "settings locked lolos");
        let r = c.delete(format!("{}/api/combos/1", base))
            .header(auth.0, auth.1).send().await.unwrap();
        assert_eq!(r.status(), 423, "combo delete locked lolos");
    }

    #[test]
    fn review4_unit_header_alias_usage_pricing_duration() {
        // T1 segmen titik/plus/tilde + akhiran sensitif.
        for h in ["x.api.key", "x+api+key", "x~session", "X-CustomKey",
                  "mytoken", "appsecret", "userpassword", "oauth",
                  "mycredential", "x-session", "isprivate",
                  "x-signature", "foosignature", "token2"] {
            assert!(is_sensitive_header(h), "{} harus sensitif", h);
        }
        for h in ["monkey", "keyboard", "x-author", "content-type",
                  "x-request-id", "tokens"] {
            assert!(!is_sensitive_header(h), "{} tidak sensitif", h);
        }
        let red = redact_secrets(
            "x.api.key=rahasia123456 x+custom+token: rahasia123456 \
             mysecret=rahasia123456 \"x~session\": \"rahasia123456\" \
             tokens=239/130 author=budi monkey=pisang123");
        assert!(!red.contains("rahasia123456"), "redaksi: {}", red);
        assert!(red.contains("tokens=239/130"), "redaksi berlebihan: {}", red);
        assert!(red.contains("author=budi"), "redaksi berlebihan: {}", red);
        // T2 alias batas output + best_of.
        for body in [json!({"max_new_tokens":11}),
                     json!({"max_tokens_to_sample":11}),
                     json!({"max_length":11}),
                     json!({"parameters":{"max_new_tokens":11}}),
                     json!({"generationConfig":{"max_length":11}})] {
            assert_eq!(translate::client_output_limit(&body), Some(11), "{}", body);
            assert!(validate_generation_params(&body).is_ok(), "{}", body);
        }
        for bad in [json!({"max_new_tokens":0}), json!({"max_length":-1}),
                    json!({"max_tokens_to_sample":"10"}),
                    json!({"best_of":0}), json!({"best_of":129}),
                    json!({"best_of":"3"}), json!({"best_of":1.5})] {
            assert!(validate_generation_params(&bad).is_err(), "{}", bad);
        }
        assert_eq!(generation_n(&json!({"n":2,"best_of":5})), 5);
        assert_eq!(generation_n(&json!({"n":5,"best_of":2})), 5);
        let mut norm = json!({"model":"m","max_tokens":100,
            "max_new_tokens":33,"max_length":50,"best_of":1,
            "parameters":{"max_new_tokens":44,"temperature":0.5}});
        normalize_output_limit(&mut norm);
        assert_eq!(norm["max_tokens"], 33);
        assert!(norm.get("max_new_tokens").is_none()
            && norm.get("max_length").is_none()
            && norm.get("best_of").is_none(), "alias mentah: {}", norm);
        assert!(norm["parameters"].get("max_new_tokens").is_none());
        // S2 tanpa max_tokens: default 4096 semua format upstream.
        let bare = json!({"model":"m",
            "messages":[{"role":"user","content":"hai"}]});
        let mut norm = bare.clone();
        normalize_output_limit(&mut norm);
        assert_eq!(norm["max_tokens"], 4096);
        for (format, base) in [("openai", "https://x.test/v1")] {
            let (_, b) = upstream_request(
                &mock_target(format, format, base, "m"), &bare);
            assert_eq!(b["max_tokens"], 4096, "{}: {}", format, b);
        }
        let (_, b) = upstream_request(
            &mock_target("anthropic", "anthropic", "https://x.test", "m"), &bare);
        assert_eq!(b["max_tokens"], 4096, "anthropic: {}", b);
        let (_, b) = upstream_request(
            &mock_target("gemini", "gemini", "https://x.test/v1beta/models", "m"), &bare);
        assert_eq!(b["generationConfig"]["maxOutputTokens"], 4096, "gemini: {}", b);
        let (_, b) = upstream_request(
            &mock_target("ollama", "ollama", "https://x.test", "m"), &bare);
        assert_eq!(b["options"]["num_predict"], 4096, "ollama: {}", b);
        let (_, b) = upstream_request(
            &mock_target("openai", "openai", "https://x.test/v1/responses", "m"), &bare);
        assert_eq!(b["max_output_tokens"], 4096, "responses: {}", b);
        // S1 usage parsial floor per komponen; lengkap dipercaya.
        assert_eq!(reconcile_usage((None, None, Some(3)), 10, 5, 100),
                   (10, 90));
        assert_eq!(reconcile_usage((Some(2), None, None), 10, 5, 100),
                   (10, 90));
        assert_eq!(reconcile_usage((None, Some(2), None), 10, 5, 100),
                   (10, 90));
        assert_eq!(reconcile_usage((Some(2), Some(1), Some(3)), 10, 5, 100),
                   (2, 1));
        assert_eq!(reconcile_usage((Some(2), Some(1), Some(50)), 10, 5, 100),
                   (2, 48));
        assert_eq!(reported_usage_components(
            &json!({"usage":{"prompt_tokens":-1,"total_tokens":7}})),
            (None, None, Some(7)));
        // Aggregate SSE usage total saja tidak dibuang/dinolkan.
        let agg = aggregate_sse(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"halo\"}}],\"usage\":{\"total_tokens\":3}}\n\ndata: [DONE]\n",
            "m").unwrap();
        assert_eq!(agg["usage"]["total_tokens"], 3);
        assert!(agg["usage"].get("prompt_tokens").is_none(), "{}", agg);
        // S2 durasi media/transkripsi.
        assert_eq!(media_duration_seconds(&json!({"duration":"1:30"})), Some(90.0));
        assert!(media_estimate_tokens(&json!({"model":"x/y","duration":600}))
            >= 600 * 128);
        assert!(media_estimate_tokens(&json!({"model":"x/y","duration":"600s","n":2}))
            >= 600 * 128 * 2);
        assert_eq!(transcription_estimate_tokens(64, None), 8192);
        assert!(transcription_estimate_tokens(2_500_000, None) >= 20_000);
        assert!(transcription_estimate_tokens(64, Some(3600.0)) >= 3600 * 128);
        // S3 pricing case.
        assert_eq!(normalize_pricing_model(" GPT-4O "), "gpt-4o");
        let db = tmp_db("review4-pricing-unit");
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO pricing(provider,model,input_usd_per_1m,output_usd_per_1m) VALUES('OpenAI','GPT-CUSTOM-4',1,2)", []).unwrap();
            let map = pricing_map(&conn);
            assert!(pricing_known(&map, "openai", "gpt-custom-4"));
            assert!(pricing_known(&map, "OPENAI", "GPT-Custom-4"));
            assert_eq!(cost_from_map(&map, "OpenAI", "gpt-CUSTOM-4",
                                     1_000_000, 0, false), 1.0);
            // Delete case beda benar-benar menghapus.
            assert_eq!(delete_pricing_alias_rows(
                &conn, "pricing", "openai", "gpt-custom-4", false), 1);
            assert_eq!(delete_pricing_alias_rows(
                &conn, "pricing", "openai", "gpt-custom-4", false), 0);
        }
        // Dashboard: search per kata + laporan duplikat tidak dobel.
        let html = dashboard_html();
        assert!(html.contains("function localSearch(q)"), "search lokal hilang");
        assert!(!html.contains("/api/providers"), "endpoint lama di dashboard");
        assert!(!html.contains("/api/provider-config"), "config lama di dashboard");
        assert!(html.contains("r.result !== \"duplikat\""),
            "laporan duplikat dobel");
    }

    #[tokio::test]
    async fn review4_gateway_partial_usage_alias_wildcard_combo_bulk() {
        use axum::routing::{get, post};
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen_chat = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions", post(move |Json(b): Json<Value>| {
                let seen = seen_chat.clone();
                async move {
                    seen.lock().unwrap().push(b.clone());
                    let model = b["model"].as_str().unwrap_or("m1").to_string();
                    let usage = match model.as_str() {
                        "m-total" => json!({"total_tokens":3}),
                        "m-prompt" => json!({"prompt_tokens":2}),
                        "m-complete" => json!({"prompt_tokens":2,
                            "completion_tokens":1,"total_tokens":3}),
                        _ => json!({"prompt_tokens":2,"completion_tokens":1}),
                    };
                    Json(json!({"id":"c","object":"chat.completion",
                        "model":model,"choices":[{"index":0,
                            "message":{"role":"assistant","content":"ok"},
                            "finish_reason":"stop"}],"usage":usage}))
                }
            }))
            .route("/v1/audio/voices", get(|| async {
                Json(json!({"voices":[{"id":"v1"}]}))
            }))
            .route("/v1/search", post(|| async {
                Json(json!({"results":[{"title":"Hasil"}]}))
            }))
            .route("/v1/audio/transcriptions", post(|| async {
                Json(json!({"text":"halo","duration":600}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("review4-int");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // T1 header titik/plus/tilde/akhiran: list teredaksi.
        let r = c.post(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Cust4","prefix":"cust4",
                "base_url":format!("{}/v1", up),"api_key":"sk-cust4",
                "format":"openai",
                "models":["m1","m-total","m-prompt","m-complete","whisper-1"],
                "headers":{"x.api.key":"rahasia-titik",
                    "x+custom+token":"rahasia-plus",
                    "x~session":"rahasia-tilde",
                    "X-CustomKey":"rahasia-akhiran",
                    "X-Request-Id":"boleh-tampil"},
                "enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let cid4 = r.json::<Value>().await.unwrap()["id"].as_i64().unwrap();
        let owner4 = format!("custom:{}", cid4);
        let v: Value = c.get(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let text = v.to_string();
        assert!(!text.contains("rahasia-"), "header sensitif bocor: {}", text);
        assert!(text.contains("boleh-tampil"), "header biasa ikut teredaksi");
        // Gateway key besar + kecil untuk hardcap.
        let mk_gw = |name: &str, limit: i64, am: Value, ap: Value| {
            let (c, base) = (c.clone(), base.clone());
            let name = name.to_string();
            async move {
                let r = c.post(format!("{}/api/gateway-keys", base))
                    .header(auth.0, auth.1)
                    .json(&json!({"name":name,"limit_tokens":limit,
                        "allowed_models":am,"allowed_providers":ap}))
                    .send().await.unwrap();
                assert_eq!(r.status(), 200);
                let v: Value = r.json().await.unwrap();
                (v["id"].as_i64().unwrap(),
                 v["api_key"].as_str().unwrap().to_string())
            }
        };
        let (gw_id, gw_key) = mk_gw("gw4", 10_000_000, json!([]), json!([])).await;
        let gw_auth = format!("Bearer {}", gw_key);
        let usage_total = |st: &Shared, id: i64| -> i64 {
            let conn = lock_db(st);
            conn.query_row("SELECT COALESCE(SUM(tokens_in+tokens_out),0) \
                            FROM usage WHERE gateway_key_id=?1",
                params![id], |r| r.get(0)).unwrap()
        };
        let chat = |model: &str, extra: Value| {
            let (c, base, gw_auth) = (c.clone(), base.clone(), gw_auth.clone());
            let model = model.to_string();
            async move {
                let mut body = json!({"model":model,
                    "messages":[{"role":"user","content":"hai"}]});
                for (k, val) in extra.as_object().unwrap() {
                    body[k] = val.clone();
                }
                c.post(format!("{}/v1/chat/completions", base))
                    .header("Authorization", gw_auth).json(&body)
                    .send().await.unwrap()
            }
        };
        // S1 usage parsial tercatat >= batas output; lengkap kecil.
        for model in ["cust4/m-total", "cust4/m-prompt"] {
            let before = usage_total(&st, gw_id);
            let r = chat(model, json!({"max_tokens":100})).await;
            assert_eq!(r.status(), 200, "{}", model);
            assert!(usage_total(&st, gw_id) - before >= 100,
                "usage parsial {} mengecil: {}",
                model, usage_total(&st, gw_id) - before);
        }
        let before = usage_total(&st, gw_id);
        let r = chat("cust4/m-complete", json!({"max_tokens":100})).await;
        assert_eq!(r.status(), 200);
        assert_eq!(usage_total(&st, gw_id) - before, 3,
            "usage lengkap ikut di-floor");
        // T2 alias dinormalisasi, tidak diteruskan mentah.
        let r = chat("cust4/m1", json!({"max_tokens":100,
            "max_new_tokens":33,"max_length":50})).await;
        assert_eq!(r.status(), 200);
        {
            let seen = seen.lock().unwrap();
            let last = seen.last().unwrap();
            assert_eq!(last["max_tokens"], 33, "alias: {}", last);
            assert!(last.get("max_new_tokens").is_none()
                && last.get("max_length").is_none(), "alias mentah: {}", last);
        }
        for extra in [json!({"max_length":-1}), json!({"best_of":0}),
                      json!({"max_tokens_to_sample":"10"})] {
            let r = chat("cust4/m1", extra.clone()).await;
            assert_eq!(r.status(), 400, "invalid diterima: {}", extra);
        }
        // best_of ikut hardcap: limit 500, best_of 10 x 100 token.
        let (_, small_key) = mk_gw("small4", 500, json!([]), json!([])).await;
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", small_key))
            .json(&json!({"model":"cust4/m1","best_of":10,"max_tokens":100,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "best_of menembus hardcap");
        // S2 tanpa max_tokens upstream menerima 4096.
        let r = chat("cust4/m1", json!({})).await;
        assert_eq!(r.status(), 200);
        assert_eq!(seen.lock().unwrap().last().unwrap()["max_tokens"], 4096);
        // S2 transkripsi durasi respons 600 detik tercatat jujur.
        let before = usage_total(&st, gw_id);
        let boundary = "----review4boundary";
        let mut mp: Vec<u8> = Vec::new();
        mp.extend_from_slice(format!(
            "--{0}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncust4/whisper-1\r\n\
             --{0}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n", boundary).as_bytes());
        mp.extend_from_slice(&[1u8; 64]);
        mp.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header("Authorization", &gw_auth)
            .header("Content-Type",
                    format!("multipart/form-data; boundary={}", boundary))
            .body(mp).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(usage_total(&st, gw_id) - before >= 600 * 128,
            "durasi transkripsi diabaikan: {}",
            usage_total(&st, gw_id) - before);
        // Rendah wildcard voices/search konsisten.
        let (_, k_cover) = mk_gw("cover4", 100000, json!(["cust4*"]), json!([])).await;
        let (_, k_partial) = mk_gw("partial4", 100000, json!(["cust4/m*"]), json!([])).await;
        let (_, k_star) = mk_gw("star4", 100000, json!([]), json!(["*"])).await;
        for (key, want, label) in [(&k_cover, 200, "cust4* voices"),
                                   (&k_partial, 403, "cust4/m* voices"),
                                   (&k_star, 200, "provider * voices")] {
            let r = c.get(format!("{}/v1/audio/voices?provider=cust4", base))
                .header("Authorization", format!("Bearer {}", key))
                .send().await.unwrap();
            assert_eq!(r.status().as_u16(), want, "{}", label);
        }
        let r = c.post(format!("{}/v1/search", base))
            .header("Authorization", format!("Bearer {}", k_cover))
            .json(&json!({"model":"cust4/*","query":"halo"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "search model prefix/* ditolak");
        // S3 pricing case simpan/hapus + delete jujur.
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"items":[
                {"provider":"OPENAI","model":"GPT-5.4-MINI",
                 "input_usd_per_1m":1.0,"output_usd_per_1m":2.0},
                {"provider":"openai","model":"gpt-5.4-mini",
                 "input_usd_per_1m":1.0,"output_usd_per_1m":2.0}]}))
            .send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["saved"], 1, "pricing duplikat case dihitung dobel: {}", v);
        {
            let conn = lock_db(&st);
            let row: (String, String) = conn.query_row(
                "SELECT provider,model FROM pricing WHERE lower(model)='gpt-5.4-mini'",
                [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
            assert_eq!(row, ("openai".to_string(), "gpt-5.4-mini".to_string()));
        }
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"delete_items":[
                {"provider":"OpenAi","model":"GPT-5.4-Mini"}]}))
            .send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["deleted"], 1, "delete case tidak menghapus: {}", v);
        let r = c.put(format!("{}/api/pricing", base)).header(auth.0, auth.1)
            .json(&json!({"delete_items":[
                {"provider":"openai","model":"gpt-5.4-mini"}]}))
            .send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["deleted"], 0, "delete kedua mengarang: {}", v);
        // Combo legacy member telanjang kanonis ke custom pemiliknya.
        {
            let conn = lock_db(&st);
            conn.execute("INSERT INTO combos(name,members,strategy) \
                          VALUES('legacy4','[\"m1\"]','fallback')",
                         []).unwrap();
        }
        invalidate_caches(&st);
        assert!(gateway_model_allowed(&st,
            &["cust4/m1".to_string()], &[], "legacy4"),
            "restriksi combo telanjang menolak leaf kanonis");
        assert!(!gateway_model_allowed(&st,
            &["cust4/whisper-1".to_string()], &[], "legacy4"),
            "restriksi combo telanjang bocor");
        let v: Value = c.get(format!("{}/v1/models", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let combo = v["data"].as_array().unwrap().iter()
            .find(|m| m["id"] == "legacy4")
            .unwrap_or_else(|| panic!("combo legacy tidak tampil: {}", v));
        assert_eq!(combo["members"][0], "cust4/m1",
            "member telanjang tidak dikanoniskan: {}", combo);
        // Rendah bulk duplikat: label laporan + hitungan duplikat.
        let v: Value = c.post(format!("{}/api/pool/{}/keys/bulk", base, owner4))
            .header(auth.0, auth.1)
            .json(&json!({"text":"utama4|sk-bulk-review4\ncadangan4|sk-bulk-review4"}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["added"], 1, "bulk: {}", v);
        assert_eq!(v["duplicates"], 1, "bulk: {}", v);
        assert_eq!(v["results"][1]["label"], "utama4",
            "label duplikat bukan label tersimpan: {}", v);
        let key_id: i64 = { let conn = lock_db(&st);
            conn.query_row("SELECT id FROM pool_keys WHERE label='utama4'",
                [], |r| r.get(0)).unwrap() };
        let v: Value = c.post(format!("{}/api/pool/bulk", base))
            .header(auth.0, auth.1)
            .json(&json!({"owner":owner4,"action":"disable",
                "ids":[key_id, key_id]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(v["total"], 1, "bulk action: {}", v);
        assert_eq!(v["duplicates"], 1, "bulk action duplikat hilang: {}", v);
        assert_eq!(v["requested"], 2, "bulk action: {}", v);
    }

    #[test]
    fn review5_unit_header_multiplier_media_pricing_allowed_elf() {
        // Sedang: x-pass/pass-word sensitif, bypass/compass tidak.
        for h in ["x-pass", "pass-word", "X-Pass", "pass",
                  "x.pass.word", "X-Pass-Word"] {
            assert!(is_sensitive_header(h), "{} harus sensitif", h);
        }
        for h in ["bypass", "compass", "x-bypass", "x-compass",
                  "passenger", "passage", "x-request-id"] {
            assert!(!is_sensitive_header(h), "{} tidak sensitif", h);
        }
        let red = redact_secrets(
            "x-pass=rahasia123456 pass-word: rahasia123456 \
             bypass=boleh123 compass=boleh456");
        assert!(!red.contains("rahasia123456"), "redaksi pass: {}", red);
        assert!(red.contains("bypass=boleh123")
            && red.contains("compass=boleh456"),
            "redaksi berlebihan: {}", red);
        // Sedang: multiplier bersarang validasi + hitung.
        assert_eq!(generation_n(&json!({"parameters":{"best_of":5}})), 5);
        assert_eq!(generation_n(
            &json!({"generationConfig":{"candidateCount":4}})), 4);
        assert_eq!(generation_n(&json!({"num_return_sequences":3})), 3);
        assert_eq!(generation_n(
            &json!({"parameters":{"num_return_sequences":6}})), 6);
        assert_eq!(generation_n(&json!({"n":2,
            "generationConfig":{"candidateCount":3}})), 3);
        assert_eq!(generation_n(&json!({"best_of":2,
            "parameters":{"best_of":7}})), 7);
        for bad in [json!({"parameters":{"best_of":0}}),
                    json!({"parameters":{"best_of":129}}),
                    json!({"generationConfig":{"candidateCount":"3"}}),
                    json!({"generationConfig":{"candidateCount":1.5}}),
                    json!({"num_return_sequences":0}),
                    json!({"parameters":{"num_return_sequences":-2}}),
                    json!({"candidateCount":200})] {
            assert!(validate_generation_params(&bad).is_err(),
                    "multiplier invalid diterima: {}", bad);
        }
        assert!(estimate_tokens(&json!({"model":"x/m","max_tokens":100,
            "parameters":{"best_of":10},
            "messages":[{"role":"user","content":"hai"}]})) >= 1000);
        // Buang/dikanoniskan: alias jadi n/best_of atas saja.
        let mut norm = json!({"model":"m","n":2,"max_tokens":100,
            "parameters":{"best_of":5,"temperature":0.5},
            "generationConfig":{"candidateCount":3},
            "num_return_sequences":4});
        normalize_output_limit(&mut norm);
        assert_eq!(norm["n"], 4, "alias n tidak dikanoniskan: {}", norm);
        assert_eq!(norm["best_of"], 5, "best_of bersarang hilang: {}", norm);
        assert!(norm.get("num_return_sequences").is_none()
            && norm["parameters"].get("best_of").is_none()
            && norm["generationConfig"].get("candidateCount").is_none(),
            "alias multiplier mentah: {}", norm);
        assert_eq!(norm["parameters"]["temperature"], 0.5);
        // Gemini menerima candidateCount dari n kanonis.
        let (_, b) = upstream_request(
            &mock_target("gemini", "gemini", "https://x.test/v1beta/models", "m"),
            &json!({"model":"m","max_tokens":44,
                    "generationConfig":{"candidateCount":3},
                    "messages":[{"role":"user","content":"hai"}]}));
        assert_eq!(b["generationConfig"]["candidateCount"], 3,
                   "gemini candidateCount: {}", b);
        // Media tanpa batas: alias dibuang, max_tokens tidak diinjeksi.
        let mut media = json!({"model":"x/y","prompt":"kucing",
            "generationConfig":{"candidateCount":3}});
        normalize_output_limit_inner(&mut media, false);
        assert_eq!(media["n"], 3);
        assert!(media.get("max_tokens").is_none()
            && media["generationConfig"].get("candidateCount").is_none(),
            "media alias: {}", media);
        // Rendah: media num_* + duration_ms estimasi + validasi.
        assert!(media_estimate_tokens(
            &json!({"model":"x/y","num_images":4})) >= 4 * 8192);
        assert!(media_estimate_tokens(
            &json!({"model":"x/y","input":{"num_outputs":3}})) >= 3 * 8192);
        assert!(media_estimate_tokens(
            &json!({"model":"x/y","parameters":{"num_videos":2}}))
            >= 2 * 8192);
        assert_eq!(media_duration_seconds(&json!({"duration_ms":90000})),
                   Some(90.0));
        assert_eq!(media_duration_seconds(
            &json!({"duration":5,"duration_ms":600000})), Some(600.0));
        assert!(media_estimate_tokens(&json!({"model":"x/y",
            "num_videos":2,"duration_ms":600000})) >= 600 * 128 * 2);
        for bad in [json!({"num_images":0}),
                    json!({"input":{"num_outputs":129}}),
                    json!({"num_videos":"2"}),
                    json!({"duration_ms":0}),
                    json!({"duration_ms":-5}),
                    json!({"duration_ms":"rusak"}),
                    json!({"duration_ms":86_400_001})] {
            assert!(validate_generation_params(&bad).is_err(),
                    "media invalid diterima: {}", bad);
        }
        assert!(validate_generation_params(
            &json!({"num_images":2,"duration_ms":"60000"})).is_ok());
        // Tinggi: lookup pricing normalisasi case provider/model.
        let mut map = HashMap::new();
        map.insert(("openai".to_string(), "gpt-4o".to_string()), (2.5, 10.0));
        assert_eq!(pricing_lookup(&map, "OpenAI", "GPT-4O"),
                   Some((2.5, 10.0)));
        assert_eq!(pricing_lookup(&map, " openai ", " gpt-4o "),
                   Some((2.5, 10.0)));
        assert_eq!(pricing_lookup(&map, "groq", "gpt-4o"), None);
        // Rendah: allowed_models case konsisten.
        assert!(model_entry_allowed(&["OC/GPT-4O".into()], "oc/gpt-4o"));
        assert!(model_entry_allowed(&["oc/gpt-4o".into()], "OC/GPT-4O"));
        assert!(model_entry_allowed(&["OC/*".into()], "oc/gpt-4o"));
        assert!(model_entry_allowed(&["OC/GPT*".into()], "oc/gpt-4o"));
        assert!(!model_entry_allowed(&["OC/GPT-4O".into()],
                                     "oc/gpt-4o-mini"));
        assert!(!model_entry_allowed(&["OC".into()], "oc/gpt-4o"));
        // Sedang: rollback ELF terpotong/salah arch legacy ditolak
        // di resolve_bak_version dashboard.
        let dir = std::env::temp_dir().join(format!(
            "9rt-review5-elf-{}-{}", std::process::id(),
            hex_bytes(&urandom_bytes(4))));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = dir.join("nekorouter.bak");
        let data_s = dir.to_string_lossy().into_owned();
        std::fs::write(dir.join("VERSION.bak"), "0.6.0\n").unwrap();
        let valid = elf_fixture(b"binary-legacy");
        std::fs::write(&bak, &valid).unwrap();
        assert_eq!(resolve_bak_version(&exe, &bak,
            &hex_bytes(&sha256(&valid)), &data_s).unwrap(), "0.6.0");
        // Terpotong: header saja dan segment melewati EOF.
        let truncated = valid[..512 * 1024].to_vec();
        std::fs::write(&bak, &truncated).unwrap();
        assert!(resolve_bak_version(&exe, &bak,
            &hex_bytes(&sha256(&truncated)), &data_s).is_err(),
            "ELF terpotong legacy diterima");
        let mut segment_beyond = valid.clone();
        segment_beyond[64 + 32..64 + 40]
            .copy_from_slice(&((valid.len() as u64) + 4096).to_le_bytes());
        segment_beyond[64 + 40..64 + 48]
            .copy_from_slice(&((valid.len() as u64) + 4096).to_le_bytes());
        std::fs::write(&bak, &segment_beyond).unwrap();
        assert!(resolve_bak_version(&exe, &bak,
            &hex_bytes(&sha256(&segment_beyond)), &data_s).is_err(),
            "ELF segment melewati EOF legacy diterima");
        // Salah arch: machine lain dari host.
        let mut wrong_arch = valid.clone();
        let wrong_machine: u16 =
            if std::env::consts::ARCH == "aarch64" { 62 } else { 183 };
        wrong_arch[18..20].copy_from_slice(&wrong_machine.to_le_bytes());
        std::fs::write(&bak, &wrong_arch).unwrap();
        assert!(resolve_bak_version(&exe, &bak,
            &hex_bytes(&sha256(&wrong_arch)), &data_s).is_err(),
            "ELF salah arch legacy diterima");
        assert!(read_regular_binary(&bak).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn review5_gateway_pricing_case_multiplier_media_header() {
        use axum::routing::post;
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen_chat = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions", post(move |Json(b): Json<Value>| {
                let seen = seen_chat.clone();
                async move {
                    seen.lock().unwrap().push(b.clone());
                    Json(json!({"id":"c","object":"chat.completion",
                        "model":b["model"],
                        "choices":[{"index":0,
                            "message":{"role":"assistant","content":"ok"},
                            "finish_reason":"stop"}],
                        "usage":{"prompt_tokens":2,"completion_tokens":1}}))
                }
            }))
            .route("/v1/images/generations", post(|Json(b): Json<Value>| async move {
                Json(json!({"data":[{"url":"http://x/y.png"}],
                            "num_images":b["num_images"]}))
            }))
            .route("/v1/videos/generations", post(|Json(_b): Json<Value>| async move {
                Json(json!({"data":[{"url":"http://x/y.mp4"}]}))
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let db = tmp_db("review5-int");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Header x-pass/pass-word teredaksi, bypass/compass tampil.
        let r = c.post(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Cust5","prefix":"cust5",
                "base_url":format!("{}/v1", up),"api_key":"sk-cust5",
                "format":"openai","models":["M1","m2"],
                "headers":{"x-pass":"rahasia-pass",
                    "pass-word":"rahasia-password",
                    "bypass":"boleh-bypass","compass":"boleh-compass"},
                "enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1).send().await.unwrap().json().await.unwrap();
        let text = v.to_string();
        assert!(!text.contains("rahasia-pass"),
                "header pass bocor: {}", text);
        assert!(text.contains("boleh-bypass")
            && text.contains("boleh-compass"),
            "header biasa ikut teredaksi: {}", text);
        // Pricing mahal tersimpan case campuran.
        let r = c.put(format!("{}/api/pricing", base))
            .header(auth.0, auth.1)
            .json(&json!({"items":[{"provider":"CUST5","model":"m1",
                "input_usd_per_1m":100.0,"output_usd_per_1m":100.0}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let mk_gw = |name: &str, limit_tokens: i64, limit_usd: f64,
                     am: Value| {
            let (c, base) = (c.clone(), base.clone());
            let name = name.to_string();
            async move {
                let r = c.post(format!("{}/api/gateway-keys", base))
                    .header(auth.0, auth.1)
                    .json(&json!({"name":name,
                        "limit_tokens":limit_tokens,"limit_usd":limit_usd,
                        "allowed_models":am,"allowed_providers":[]}))
                    .send().await.unwrap();
                assert_eq!(r.status(), 200);
                let v: Value = r.json().await.unwrap();
                v["api_key"].as_str().unwrap().to_string()
            }
        };
        // Tinggi + rendah: allowed case beda lolos restriksi, lalu
        // reservasi USD kena harga 100/1M (bukan default 3/1M):
        // estimasi ~1010 token = $0,101 > limit $0,05 -> 429.
        let usd_key = mk_gw("usd5", 0, 0.05, json!(["CUST5/M1"])).await;
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", usd_key))
            .json(&json!({"model":"cust5/M1","max_tokens":1000,
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429,
                   "reservasi USD case pricing menembus limit");
        // Multiplier bersarang ikut hardcap token.
        let small_key = mk_gw("small5", 500, 0.0, json!(["CUST5/*"])).await;
        for extra in [json!({"parameters":{"best_of":10}}),
                      json!({"generationConfig":{"candidateCount":10}}),
                      json!({"num_return_sequences":10})] {
            let mut body = json!({"model":"cust5/m2","max_tokens":100,
                "messages":[{"role":"user","content":"hai"}]});
            for (k, val) in extra.as_object().unwrap() {
                body[k] = val.clone();
            }
            let r = c.post(format!("{}/v1/chat/completions", base))
                .header("Authorization", format!("Bearer {}", small_key))
                .json(&body).send().await.unwrap();
            assert_eq!(r.status(), 429,
                       "multiplier bersarang menembus hardcap: {}", extra);
        }
        // Multiplier valid diteruskan kanonis, alias dibuang.
        let big_key = mk_gw("big5", 10_000_000, 0.0, json!([])).await;
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", big_key))
            .json(&json!({"model":"cust5/m2","max_tokens":10,
                "generationConfig":{"candidateCount":3},
                "parameters":{"best_of":2},
                "messages":[{"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        {
            let seen = seen.lock().unwrap();
            let last = seen.last().unwrap();
            assert_eq!(last["n"], 3, "candidateCount kanonis: {}", last);
            assert!(last.get("generationConfig")
                        .map(|g| g.get("candidateCount").is_none())
                        .unwrap_or(true)
                && last["parameters"].get("best_of").is_none()
                && last.get("best_of").is_none(),
                "alias multiplier mentah/redundan: {}", last);
        }
        for extra in [json!({"parameters":{"best_of":0}}),
                      json!({"generationConfig":{"candidateCount":"3"}}),
                      json!({"num_return_sequences":129})] {
            let mut body = json!({"model":"cust5/m2",
                "messages":[{"role":"user","content":"hai"}]});
            for (k, val) in extra.as_object().unwrap() {
                body[k] = val.clone();
            }
            let r = c.post(format!("{}/v1/chat/completions", base))
                .header("Authorization", format!("Bearer {}", big_key))
                .json(&body).send().await.unwrap();
            assert_eq!(r.status(), 400,
                       "multiplier invalid diterima: {}", extra);
        }
        // Rendah media: num_images/duration_ms ikut hardcap.
        let media_key = mk_gw("media5", 20000, 0.0, json!([])).await;
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", format!("Bearer {}", media_key))
            .json(&json!({"model":"cust5/m2","prompt":"kucing",
                          "num_images":4}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "num_images menembus hardcap");
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", format!("Bearer {}", media_key))
            .json(&json!({"model":"cust5/m2","prompt":"kucing",
                          "num_images":2}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "num_images valid ditolak");
        let r = c.post(format!("{}/v1/videos/generations", base))
            .header("Authorization", format!("Bearer {}", media_key))
            .json(&json!({"model":"cust5/m2","prompt":"kucing",
                          "num_videos":1,"duration_ms":600000}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429, "duration_ms menembus hardcap");
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", format!("Bearer {}", media_key))
            .json(&json!({"model":"cust5/m2","prompt":"kucing",
                          "num_images":0}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "num_images invalid diterima");
    }

    #[test]
    fn review6_unit_header_multiplier_duration_allowed_multipart() {
        // Sedang: header pwd/pin/otp/access-code/userpass sensitif,
        // kata mirip tidak ikut.
        for h in ["pwd", "x-pwd", "mypwd", "pin", "x-pin", "pin-code",
                  "otp", "x-otp", "otp-code", "access-code",
                  "x-access-code", "userpass", "x-userpass",
                  "user-pass", "userpwd"] {
            assert!(is_sensitive_header(h), "header {} harus sensitif", h);
        }
        for h in ["spin", "shipping", "pinterest", "bypass", "compass"] {
            assert!(!is_sensitive_header(h), "header {} ikut sensitif", h);
        }
        let redacted = redact_secrets(
            "pwd=rahasia1 pin: rahasia2 otp=rahasia3 \
             access-code=rahasia4 userpass=rahasia5 spin=boleh");
        for secret in ["rahasia1", "rahasia2", "rahasia3",
                       "rahasia4", "rahasia5"] {
            assert!(!redacted.contains(secret),
                    "redaksi bocor {}: {}", secret, redacted);
        }
        assert!(redacted.contains("boleh"), "spin ikut teredaksi: {}", redacted);
        // Sedang: multiplier input.* dan *.n bersarang.
        assert_eq!(generation_n(&json!({"input":{"n":5}})), 5);
        assert_eq!(generation_n(&json!({"parameters":{"n":6}})), 6);
        assert_eq!(generation_n(&json!({"options":{"n":7}})), 7);
        assert_eq!(generation_n(&json!({"config":{"bestOf":8}})), 8);
        assert_eq!(generation_n(&json!({"input":{"candidateCount":4}})), 4);
        assert_eq!(generation_n(&json!({"input":{"parameters":{"n":9}}})), 9);
        for bad in [json!({"input":{"n":0}}),
                    json!({"parameters":{"n":"3"}}),
                    json!({"config":{"n":129}}),
                    json!({"input":{"numImages":0}}),
                    json!({"parameters":{"numVideos":"2"}})] {
            assert!(validate_generation_params(&bad).is_err(),
                    "multiplier invalid diterima: {}", bad);
        }
        // parameters.n dipromosikan, input.n native dipertahankan
        // tanpa promosi (anti pengali ganda).
        let mut b = json!({"parameters":{"n":6},"input":{"n":5}});
        canonicalize_multipliers(&mut b);
        assert_eq!(b["n"], 6);
        assert!(b["parameters"].get("n").is_none());
        assert_eq!(b["input"]["n"], 5);
        // Rendah: alias media camelCase ikut multiplier/estimasi.
        assert_eq!(media_multiplier(&json!({"numImages":4})), 4);
        assert_eq!(media_multiplier(&json!({"input":{"numOutputs":3}})), 3);
        assert_eq!(media_multiplier(
            &json!({"parameters":{"numVideos":2}})), 2);
        // Rendah: duration alias/camelCase + validasi.
        assert_eq!(media_duration_seconds(
            &json!({"durationSeconds":90})), Some(90.0));
        assert_eq!(media_duration_seconds(
            &json!({"input":{"durationMs":60000}})), Some(60.0));
        assert_eq!(media_duration_seconds(
            &json!({"duration":"60000ms"})), Some(60.0));
        assert_eq!(media_duration_seconds(
            &json!({"duration_ms":"60s"})), Some(60.0));
        assert_eq!(media_duration_seconds(
            &json!({"parameters":{"duration":"1:30"}})), Some(90.0));
        for bad in [json!({"duration":-1}),
                    json!({"duration":"rusak"}),
                    json!({"duration":"1:90"}),
                    json!({"durationSeconds":90000}),
                    json!({"durationMs":86400001}),
                    json!({"input":{"duration":0}})] {
            assert!(validate_generation_params(&bad).is_err(),
                    "duration invalid diterima: {}", bad);
        }
        // Rendah: allowed custom:id/model + wildcard konsisten.
        let db = tmp_db("review6-allowed");
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            conn.execute(
                "INSERT INTO custom_providers(id,name,prefix,base_url,\
                 api_key,format,models,headers,enabled) VALUES\
                 (7,'Cust7','cust7','https://api.contoh.com/v1','k',\
                 'openai','[\"m1\",\"m2\"]','{}',1)", []).unwrap();
        }
        let am = |entries: &[&str]| entries.iter()
            .map(|e| e.to_string()).collect::<Vec<_>>();
        assert!(model_entry_allowed_st(&st, &am(&["custom:7/m1"]),
                                       "cust7/m1"));
        assert!(!model_entry_allowed_st(&st, &am(&["custom:7/m1"]),
                                        "cust7/m2"));
        assert!(model_entry_allowed_st(&st, &am(&["custom:07/*"]),
                                       "cust7/m2"));
        assert!(model_entry_allowed_st(&st, &am(&["custom:7/*"]),
                                       "custom:7/m2"));
        assert!(!model_entry_allowed_st(&st, &am(&["custom:7"]),
                                        "cust7/m1"));
        assert!(provider_allowed(&st, &am(&["custom:07"]), "cust7/m1"));
        assert!(provider_allowed(&st, &am(&["custom:*"]), "cust7/m1"));
        assert!(provider_allowed(&st, &am(&["cust7*"]), "cust7/m1"));
        assert!(!provider_allowed(&st, &am(&["elevenlabs/*"]), "el/scribe_v1"));
        assert!(provider_allowed(&st, &am(&["custom:7/m1"]), "cust7/m1"));
        assert!(!provider_allowed(&st, &am(&["custom:7/m1"]), "cust7/m2"));
        assert!(allowed_entry_covers_provider(&st, "custom:07/*",
                                              "custom:7"));
        assert!(!allowed_entry_covers_provider(&st, "custom:7/m1",
                                               "custom:7"));
        // Rendah: panjang entri allowed dibatasi 512.
        let long_ok = "a".repeat(512);
        let long_bad = "a".repeat(513);
        let gw_body = |entry: String| GatewayBody {
            name: "g".into(), note: String::new(), limit_tokens: 0,
            limit_usd: 0.0, period: "monthly".into(), expires_at: 0,
            allowed_models: vec![entry], allowed_providers: Vec::new(),
            enabled: true,
        };
        assert!(validate_gateway(&gw_body(long_ok)).is_ok());
        assert!(validate_gateway(&gw_body(long_bad)).is_err());
        // Rendah: ELF PT_LOAD/entry.
        let valid = elf_fixture(b"review6");
        assert!(cli::validate_executable_elf_bytes(&valid).is_ok());
        let mut no_entry = valid.clone();
        no_entry[24..32].copy_from_slice(&0u64.to_le_bytes());
        assert!(cli::validate_executable_elf_bytes(&no_entry).is_err(),
                "entry 0 diterima");
        let mut no_exec = valid.clone();
        no_exec[64 + 4..64 + 8].copy_from_slice(&4u32.to_le_bytes());
        assert!(cli::validate_executable_elf_bytes(&no_exec).is_err(),
                "PT_LOAD non-executable diterima");
        let mut entry_out = valid.clone();
        entry_out[24..32].copy_from_slice(
            &((valid.len() as u64) + 4096).to_le_bytes());
        assert!(cli::validate_executable_elf_bytes(&entry_out).is_err(),
                "entry di luar PT_LOAD diterima");
        let mut no_load = valid.clone();
        no_load[64..68].copy_from_slice(&0u32.to_le_bytes());
        assert!(cli::validate_executable_elf_bytes(&no_load).is_err(),
                "tanpa PT_LOAD diterima");
        let mut bad_align = valid.clone();
        bad_align[64 + 48..64 + 56].copy_from_slice(&3u64.to_le_bytes());
        assert!(cli::validate_executable_elf_bytes(&bad_align).is_err(),
                "p_align bukan pangkat dua diterima");
        // Sedang: multipart parse per boundary; teks palsu di isi
        // file tidak terbaca, duplikat terlihat sebagai dua field.
        let body = concat!(
            "--B\r\nContent-Disposition: form-data; name=\"file\"; ",
            "filename=\"a.mp3\"\r\n\r\n",
            "isi name=\"model\" palsu\r\n",
            "--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
            "cust6/whisper-1\r\n",
            "--B\r\nContent-Disposition: form-data; name=\"duration\"\r\n\r\n",
            "30\r\n--B--\r\n").as_bytes();
        let fields = parse_multipart_fields(
            body, "multipart/form-data; boundary=\"B\"").unwrap();
        let models: Vec<_> = fields.iter()
            .filter(|f| !f.is_file && f.name == "model").collect();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].value, "cust6/whisper-1");
        assert_eq!(&body[models[0].value_range.clone()],
                   b"cust6/whisper-1");
        assert_eq!(&body[models[0].name_range.clone()], b"model");
        let dup = concat!(
            "--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
            "a/m1\r\n",
            "--B\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
            "a/m2\r\n--B--\r\n").as_bytes();
        let fields = parse_multipart_fields(
            dup, "multipart/form-data; boundary=B").unwrap();
        assert_eq!(fields.iter().filter(|f| f.name == "model").count(), 2);
        assert!(parse_multipart_fields(body, "multipart/form-data").is_err());
        // Sedang: migrasi combo case-insensitive + owner custom:01.
        let db2 = tmp_db("review6-migrasi");
        {
            let conn = init_db(&db2);
            conn.execute("INSERT INTO combos(name,members,strategy) \
                          VALUES('Foo','[]','priority')", []).unwrap();
            conn.execute_batch("DROP INDEX IF EXISTS idx_combos_name_ci")
                .unwrap();
            conn.execute("INSERT INTO combos(name,members,strategy) \
                          VALUES('foo','[]','priority')", []).unwrap();
            conn.execute(
                "INSERT INTO pool_keys(owner,label,api_key) \
                 VALUES('custom:01','a','k1')", []).unwrap();
            conn.execute(
                "INSERT INTO pool_keys(owner,label,api_key) \
                 VALUES('custom:1','b','k1')", []).unwrap();
            conn.execute(
                "INSERT INTO pool_keys(owner,label,api_key) \
                 VALUES('CUSTOM:1','c','k2')", []).unwrap();
            conn.execute(
                "INSERT INTO pool_settings(owner,strategy,sticky) \
                 VALUES('custom:01','round-robin',0)", []).unwrap();
        }
        let conn = init_db(&db2);
        let mut stmt = conn.prepare(
            "SELECT name FROM combos ORDER BY id").unwrap();
        let names: Vec<String> = stmt.query_map([], |r| r.get(0))
            .unwrap().filter_map(|r| r.ok()).collect();
        assert_eq!(names, vec!["Foo".to_string(), "foo-2".to_string()]);
        let owners: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT owner FROM pool_keys ORDER BY api_key").unwrap();
            stmt.query_map([], |r| r.get(0)).unwrap()
                .filter_map(|r| r.ok()).collect()
        };
        // k1 bentrok: baris kanonis menang, alias dibuang; k2
        // dinormalisasi. Semua owner kanonis custom:1.
        assert_eq!(owners, vec!["custom:1".to_string(),
                                "custom:1".to_string()]);
        let setting_owner: String = conn.query_row(
            "SELECT owner FROM pool_settings", [], |r| r.get(0)).unwrap();
        assert_eq!(setting_owner, "custom:1");
    }

    #[tokio::test]
    async fn review6_gateway_combo_owner_media_usd_transkripsi() {
        use axum::routing::post;
        let seen = std::sync::Arc::new(
            std::sync::Mutex::new(Vec::<String>::new()));
        let seen_tr = seen.clone();
        let upstream = Router::new()
            .route("/v1/chat/completions",
                   post(|Json(b): Json<Value>| async move {
                       Json(json!({"id":"c","object":"chat.completion",
                           "model":b["model"],
                           "choices":[{"index":0,"message":{
                               "role":"assistant","content":"ok"},
                               "finish_reason":"stop"}],
                           "usage":{"prompt_tokens":2,
                                    "completion_tokens":1}}))
                   }))
            .route("/v1/images/generations",
                   post(|Json(_b): Json<Value>| async move {
                       Json(json!({"data":[{"url":"http://x/y.png"}]}))
                   }))
            .route("/v1/audio/transcriptions",
                   post(move |body: axum::body::Bytes| {
                       let seen = seen_tr.clone();
                       async move {
                           seen.lock().unwrap().push(
                               String::from_utf8_lossy(&body).into_owned());
                           Json(json!({"text":"halo"}))
                       }
                   }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await.unwrap();
        let up = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, upstream).await.unwrap()
        });
        let db = tmp_db("review6-int");
        let st = test_state(&db);
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        // Header sensitif baru teredaksi di daftar custom provider.
        let r = c.post(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Cust6","prefix":"cust6",
                "base_url":format!("{}/v1", up),"api_key":"sk-cust6",
                "format":"openai","models":["m1","whisper-1"],
                "headers":{"x-pwd":"rahasia-pwd","x-pin":"rahasia-pin",
                    "x-otp":"rahasia-otp",
                    "access-code":"rahasia-access",
                    "userpass":"rahasia-userpass","spin":"boleh-spin"},
                "enabled":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/custom-providers", base))
            .header(auth.0, auth.1).send().await.unwrap()
            .json().await.unwrap();
        let text = v.to_string();
        for secret in ["rahasia-pwd", "rahasia-pin", "rahasia-otp",
                       "rahasia-access", "rahasia-userpass"] {
            assert!(!text.contains(secret),
                    "header {} bocor: {}", secret, text);
        }
        assert!(text.contains("boleh-spin"),
                "spin ikut teredaksi: {}", text);
        // Owner custom:01 kanonis: key masuk pool custom:1,
        // duplikat lewat ejaan lain terdeteksi.
        let r = c.post(format!("{}/api/pool/custom:01/keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"api_key":"sk-pool6"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "pool custom:01 ditolak");
        let r = c.post(format!("{}/api/pool/custom:1/keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"api_key":"sk-pool6"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400,
                   "key sama lewat custom:1 tidak terdeteksi duplikat");
        let v: Value = c.get(format!("{}/api/pool", base))
            .header(auth.0, auth.1).send().await.unwrap()
            .json().await.unwrap();
        let owners: Vec<&str> = v["groups"].as_array().unwrap().iter()
            .filter_map(|g| g["owner"].as_str()).collect();
        assert!(owners.contains(&"custom:1"), "grup kanonis hilang: {}", v);
        assert!(!owners.contains(&"custom:01"),
                "grup alias terpisah: {}", v);
        // Combo case-insensitive unik: Foo lalu foo tanpa
        // konfirmasi 409, dengan konfirmasi menimpa row sama.
        let r = c.post(format!("{}/api/combos", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"Foo6","members":["cust6/m1"],
                          "strategy":"fallback"}))
            .send().await.unwrap();
        let (status, txt) = (r.status(), r.text().await.unwrap());
        assert_eq!(status, 200, "buat combo Foo6 gagal: {}", txt);
        let r = c.post(format!("{}/api/combos", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"foo6","members":["cust6/m1"],
                          "strategy":"fallback"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 409, "combo foo6 dobel diterima");
        let r = c.post(format!("{}/api/combos", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"foo6","members":["cust6/m1"],
                          "strategy":"fallback",
                          "confirm_overwrite":true}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = c.get(format!("{}/api/combos", base))
            .header(auth.0, auth.1).send().await.unwrap()
            .json().await.unwrap();
        let combo_names: Vec<&str> = v.as_array()
            .map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect())
            .unwrap_or_default();
        assert_eq!(combo_names.iter()
                       .filter(|n| n.eq_ignore_ascii_case("foo6")).count(),
                   1, "combo case dobel: {}", v);
        // Request model FOO6 mengekspansi combo yang sama.
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header(auth.0, auth.1)
            .json(&json!({"model":"FOO6","messages":[
                {"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200, "combo FOO6 tidak ter-expand");
        // Reservasi USD media combo = ekspansi eksekusi: combo
        // lama berisi member media non-chat mahal (fal-ai) yang
        // ekspansi chat tidak lihat; limit USD kecil harus 429.
        {
            let conn = lock_db(&st);
            conn.execute(
                "INSERT INTO combos(name,members,strategy) VALUES\
                 ('Media6',?1,'priority')",
                params![json!(["cust6/m1", "fal-ai/fal-ai/flux/dev"])
                            .to_string()]).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO pricing(provider,model,\
                 input_usd_per_1m,output_usd_per_1m) \
                 VALUES('fal-ai','fal-ai/flux/dev',100000.0,100000.0)",
                []).unwrap();
        }
        let mk_gw = |name: &str, limit_usd: f64, am: Value, ap: Value| {
            let (c, base) = (c.clone(), base.clone());
            let name = name.to_string();
            async move {
                let r = c.post(format!("{}/api/gateway-keys", base))
                    .header(auth.0, auth.1)
                    .json(&json!({"name":name,"limit_tokens":0,
                        "limit_usd":limit_usd,"allowed_models":am,
                        "allowed_providers":ap}))
                    .send().await.unwrap();
                assert_eq!(r.status(), 200);
                let v: Value = r.json().await.unwrap();
                v["api_key"].as_str().unwrap().to_string()
            }
        };
        let usd_key = mk_gw("usd6", 0.01, json!([]), json!([])).await;
        let r = c.post(format!("{}/v1/images/generations", base))
            .header("Authorization", format!("Bearer {}", usd_key))
            .json(&json!({"model":"media6","prompt":"kucing"}))
            .send().await.unwrap();
        assert_eq!(r.status(), 429,
                   "reservasi USD media combo melewatkan member mahal");
        // Allowed custom:01/* dan provider wildcard konsisten.
        let allowed_key = mk_gw("allowed6", 0.0,
                                json!(["custom:01/*"]), json!([])).await;
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", allowed_key))
            .json(&json!({"model":"cust6/m1","messages":[
                {"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200,
                   "allowed custom:01/* menolak model custom");
        let provider_key = mk_gw("provider6", 0.0, json!([]),
                                 json!(["custom:*"])).await;
        let r = c.post(format!("{}/v1/chat/completions", base))
            .header("Authorization", format!("Bearer {}", provider_key))
            .json(&json!({"model":"cust6/m1","messages":[
                {"role":"user","content":"hai"}]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 200,
                   "allowed provider custom:* menolak model custom");
        // Entri allowed >512 ditolak saat buat gateway key.
        let r = c.post(format!("{}/api/gateway-keys", base))
            .header(auth.0, auth.1)
            .json(&json!({"name":"panjang6","limit_tokens":0,
                "limit_usd":0.0,
                "allowed_models":["a".repeat(513)],
                "allowed_providers":[]}))
            .send().await.unwrap();
        assert_eq!(r.status(), 400, "entri allowed 513 diterima");
        // Transkripsi: duplikat model/duration ditolak 400 dan
        // upstream tidak dipanggil; field sah sesudah file berisi
        // teks palsu terbaca dan diganti presisi.
        let boundary = "----review6boundary";
        let mk_part = |name: &str, value: &str| format!(
            "--{0}\r\nContent-Disposition: form-data; name=\"{1}\"\r\n\r\n{2}\r\n",
            boundary, name, value);
        let dup_model = format!("{}{}{}--{}--\r\n",
            mk_part("model", "cust6/whisper-1"),
            mk_part("model", "cust6/m1"),
            mk_part("duration", "30"), boundary);
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header(auth.0, auth.1)
            .header("Content-Type",
                    format!("multipart/form-data; boundary={}", boundary))
            .body(dup_model).send().await.unwrap();
        assert_eq!(r.status(), 400, "model duplikat diterima");
        let dup_duration = format!("{}{}{}--{}--\r\n",
            mk_part("model", "cust6/whisper-1"),
            mk_part("duration", "30"),
            mk_part("duration", "9999"), boundary);
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header(auth.0, auth.1)
            .header("Content-Type",
                    format!("multipart/form-data; boundary={}", boundary))
            .body(dup_duration).send().await.unwrap();
        assert_eq!(r.status(), 400, "duration duplikat diterima");
        assert!(seen.lock().unwrap().is_empty(),
                "upstream dipanggil untuk multipart duplikat");
        let file_part = format!(
            "--{0}\r\nContent-Disposition: form-data; name=\"file\"; \
             filename=\"a.mp3\"\r\n\r\nisi name=\"model\" palsu\r\n",
            boundary);
        let valid = format!("{}{}{}--{}--\r\n", file_part,
            mk_part("model", "cust6/whisper-1"),
            mk_part("durationMs", "30000"), boundary);
        let r = c.post(format!("{}/v1/audio/transcriptions", base))
            .header(auth.0, auth.1)
            .header("Content-Type",
                    format!("multipart/form-data; boundary={}", boundary))
            .body(valid).send().await.unwrap();
        assert_eq!(r.status(), 200, "transkripsi sah ditolak");
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("isi name=\"model\" palsu"),
                "isi file ikut diubah: {}", sent[0]);
        assert!(sent[0].contains("\r\n\r\nwhisper-1\r\n"),
                "model upstream tidak diganti presisi: {}", sent[0]);
        assert!(!sent[0].contains("cust6/whisper-1"),
                "model prefix lolos ke upstream: {}", sent[0]);
    }

    #[tokio::test]
    async fn v012_migrasi_key_lama_ke_custom_nonaktif() {
        // Database lama: custom Tes aktif + key lama dua owner +
        // cookie lama. Init pertama membuat schema, lalu keadaan lama
        // diisi dan marker migrasi dibuang supaya init berikutnya
        // menjalankan migrasi seperti database Jack sebelum v0.12.0.
        let (_dir, db) = tmp_dir_db("v012-migrasi");
        {
            let conn = init_db(&db);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Tes','tes','https://api.contoh.com/v1','','openai','[\"m1\"]','{}',1)", []).unwrap();
            let tes = format!("custom:{}", conn.last_insert_rowid());
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES(?1,'Tes 1','sk-tes',1)", params![tes]).unwrap();
            for i in 1..=50 {
                conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('mistral',?1,?2,1)",
                    params![format!("Mistral {}", i), format!("sk-mistral-{}", i)]).unwrap();
            }
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('openrouter','OpenRouter 1','sk-or-1',1)", []).unwrap();
            conn.execute("INSERT INTO cookies(provider_id,cookie) VALUES('lama-web','cookie-nilai-lama')", []).unwrap();
            conn.execute("INSERT INTO pool_settings(owner,strategy,sticky) VALUES('mistral','round_robin',2)", []).unwrap();
            conn.execute("DELETE FROM kv WHERE k='legacy_builtin_migrated_v012'", []).unwrap();
        }
        let st = test_state(&db);
        {
            let conn = lock_db(&st);
            let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
            assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE owner NOT LIKE 'custom:%'"), 0);
            assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE label LIKE 'Mistral %' AND enabled=0"), 50);
            assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE label='OpenRouter 1' AND enabled=0"), 1);
            assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE label='cookie lama' AND enabled=0 AND api_key='cookie-nilai-lama'"), 1);
            assert_eq!(count("SELECT COUNT(*) FROM cookies"), 0);
            assert_eq!(count("SELECT COUNT(*) FROM custom_providers WHERE prefix IN ('mistral','openrouter','lama-web') AND enabled=0 AND base_url=''"), 3);
            assert_eq!(count("SELECT COUNT(*) FROM custom_providers WHERE prefix='tes' AND enabled=1"), 1);
            assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE label='Tes 1' AND enabled=1"), 1);
        }
        // Model aktif hanya custom Tes; arsip nonaktif tidak tampil.
        let base = spawn(st.clone()).await;
        let c = reqwest::Client::new();
        let auth = ("Authorization", concat!("Bearer ", "sk-test-local"));
        let v: Value = c.get(format!("{}/v1/models", base)).header(auth.0, auth.1)
            .send().await.unwrap().json().await.unwrap();
        let ids: Vec<&str> = v["data"].as_array().unwrap().iter()
            .filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(ids, vec!["tes/m1"]);
        // Init ulang tidak menggandakan arsip.
        drop(st);
        let conn = init_db(&db);
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM custom_providers WHERE prefix='mistral'",
            [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM pool_keys", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 53);
    }

    #[tokio::test]
    async fn v0121_migrasi_duplikat_tidak_gagal_diam_diam() {
        // Custom aktif berprefix sama sudah berisi key yang sama
        // dengan pool lama: migrasi tidak boleh gagal sebagai satu
        // statement dan meninggalkan key lama di owner lama.
        let (_dir, db) = tmp_dir_db("v0121-duplikat");
        {
            let conn = init_db(&db);
            conn.execute("INSERT INTO custom_providers(name,prefix,base_url,api_key,format,models,headers,enabled) VALUES('Mistral Saya','mistral','https://api.contoh.com/v1','','openai','[]','{}',1)", []).unwrap();
            let owner = format!("custom:{}", conn.last_insert_rowid());
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES(?1,'Sama','sk-sama',1)", params![owner]).unwrap();
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('mistral','Lama Sama','sk-sama',1)", []).unwrap();
            conn.execute("INSERT INTO pool_keys(owner,label,api_key,enabled) VALUES('mistral','Lama Lain','sk-lain',1)", []).unwrap();
            conn.execute("DELETE FROM kv WHERE k='legacy_builtin_migrated_v012'", []).unwrap();
        }
        let conn = init_db(&db);
        let count = |sql: &str| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE owner NOT LIKE 'custom:%'"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE api_key='sk-sama' AND enabled=1"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM pool_keys WHERE api_key='sk-lain' AND enabled=0"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM pool_keys"), 2);
    }
}
