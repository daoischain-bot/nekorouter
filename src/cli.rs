// Perintah CLI NekoRouter: status, stop, restart, log, update, doctor.
// Tanpa argumen (atau `serve`) binary jalan foreground seperti semula.
//
// Keamanan identitas (v0.9.0):
// - Server target HANYA dari pidfile di DATA_DIR terpilih. Tidak ada scan
//   /proc fallback: pendengar asing di port tidak pernah menerima API key
//   dan tidak pernah dibunuh.
// - Pidfile format baru JSON satu baris {pid,port,data_dir,exe,start_time,
//   version}. start_time = field 22 /proc/<pid>/stat, penangkal PID reuse.
// - Server baru membuktikan identitas lewat GET /healthz?challenge=<64hex>:
//   proof = hex HMAC-SHA256(local_key,
//     "nekorouter-health-v1\n{challenge}\n{pid}\n{version}\n{port}\n{data_dir}\n{start_time}")
//   CLI memverifikasi proof constant-time sebelum mengirim key ke endpoint
//   stop/update. Pidfile lama "pid port" (server 0.6.0) hanya boleh
//   di-SIGTERM sesudah verifikasi socket+exe+argv, tanpa mengirim key.
// - Operasi stop/restart/update/supervisor memakai operation lock bersama
//   shell/Rust: direktori DATA_DIR/.operation.lock (mkdir atomik) berisi
//   owner.json {pid,start_time,exe,op,created,token}.
use super::*;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
const O_NOFOLLOW: i32 = 0o400000; // Linux/Android

pub fn data_dir() -> String {
    if let Ok(d) = std::env::var("DATA_DIR") { return d; }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    let new = format!("{}/.nekorouter", home);
    // Sebelum installer memigrasi, data lama masih di ~/.9router-termux:
    // pakai itu supaya status/stop/serve menemukan data dan server lama,
    // bukan membuat database kosong baru. Sesudah migrasi, path baru menang.
    if !Path::new(&new).join("data.sqlite").exists() {
        let legacy = format!("{}/.9router-termux", home);
        if Path::new(&legacy).join("data.sqlite").exists() { return legacy; }
    }
    new
}
pub fn port() -> u16 {
    std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(20128)
}

/// Validasi env sebelum perintah apa pun (dipanggil dispatch dan main).
/// PORT: integer desimal 1..=65535 tanpa spasi/control/tanda.
/// DATA_DIR efektif: non-empty tanpa control. ROUTER_API_KEY bila ada:
/// 16..=512 byte, tanpa control/CR/LF, tanpa spasi di tepi.
pub fn validate_env() -> Result<(), String> {
    validate_env_values(
        std::env::var("PORT").ok().as_deref(),
        Some(&data_dir()),
        std::env::var("ROUTER_API_KEY").ok().as_deref(),
    )
}
fn validate_env_values(port_v: Option<&str>, data_v: Option<&str>,
                       key_v: Option<&str>) -> Result<(), String> {
    if let Some(p) = port_v {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())
            || (p.len() > 1 && p.starts_with('0')) {
            return Err(format!("PORT tidak valid: {:?} (harus integer 1..65535 tanpa spasi/leading zero)", p));
        }
        match p.parse::<u32>() {
            Ok(n) if (1..=65535).contains(&n) => {}
            _ => return Err(format!("PORT di luar rentang 1..65535: {:?}", p)),
        }
    }
    if let Some(d) = data_v {
        if d.is_empty() {
            return Err("DATA_DIR kosong".into());
        }
        if d.chars().any(|c| c.is_control() || is_bidi_control(c)) {
            return Err("DATA_DIR mengandung karakter control/bidi".into());
        }
    }
    if let Some(k) = key_v {
        if k.len() < 16 || k.len() > 512 {
            return Err("ROUTER_API_KEY harus 16..512 byte".into());
        }
        if k.chars().any(|c| c.is_control() || is_bidi_control(c)) {
            return Err("ROUTER_API_KEY mengandung karakter control/bidi/CR/LF".into());
        }
        if k.starts_with(' ') || k.ends_with(' ') {
            return Err("ROUTER_API_KEY tidak boleh diawali/diakhiri spasi".into());
        }
    }
    Ok(())
}

fn db_path() -> PathBuf { Path::new(&data_dir()).join("data.sqlite") }
fn pid_path() -> PathBuf { Path::new(&data_dir()).join("server.pid") }
fn log_path() -> PathBuf { Path::new(&data_dir()).join("server.log") }
fn color() -> bool { term_color_stdout() }
fn ok(s: &str) -> String { ansi(C_OK, s, color()) }
fn bad(s: &str) -> String { ansi(C_ERR, s, color()) }
fn warn(s: &str) -> String { ansi(C_WARN, s, color()) }
fn dim(s: &str) -> String { ansi(C_DIM, s, color()) }
fn label(s: &str) -> String { ansi(C_LABEL, &format!("{:<14}", s), color()) }
/// Buang control + bidi override/isolate/mark (anti spoofing terminal/log).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}
fn strip_bidi_control(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() && !is_bidi_control(*c)).collect()
}
fn clean(s: &str) -> String { strip_bidi_control(s) }

pub fn help_text() -> String {
    format!("NekoRouter v{}\n\nPakai: nekorouter [perintah]\n\nPerintah:\n  (tanpa)     jalan foreground, banner + log di terminal ini\n  serve       sama seperti tanpa argumen\n  status      cek server jalan atau tidak, versi, port, PID\n  stop        hentikan server gateway sendiri dengan aman\n  restart     stop lalu jalan lagi di background, log ke server.log\n  log [n]     tampilkan n log request terakhir (default 50), -f mengikuti\n  update      update binary terverifikasi SHA256, rollback bila gagal\n  rollback    kembali ke binary backup (.bak), tukar posisi dengan binary sekarang\n  doctor      cek port, data, key, custom aktif, disk, wake-lock\n  version     tampilkan versi\n  help        bantuan ini\n", VERSION)
}

/// None = jalan server foreground. Some(kode) = perintah CLI selesai.
pub async fn dispatch(args: &[String]) -> Option<i32> {
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();
    // help/version tidak menyentuh env/port/data: env tidak valid tidak
    // boleh menolak bantuan atau cek versi (jalan keluar saat env rusak).
    if rest.is_empty() && matches!(cmd, "help" | "--help" | "-h") {
        print!("{}", help_text());
        return Some(0);
    }
    if rest.is_empty() && matches!(cmd, "version" | "--version" | "-V") {
        println!("v{}", VERSION);
        return Some(0);
    }
    if let Err(e) = validate_env() {
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return Some(2);
    }
    if cmd == "__supervise-update" {
        return Some(supervise_update_cmd(&rest));
    }
    let no_extra = ["status", "stop", "restart", "update", "rollback", "doctor",
                    "version", "--version", "-V", "help", "--help", "-h", "", "serve"];
    if no_extra.contains(&cmd) && !rest.is_empty() {
        eprintln!("{} perintah {} tidak menerima argumen: {}",
                  bad("GAGAL:"), clean(cmd), clean(&rest.join(" ")));
        return Some(2);
    }
    let code = match cmd {
        "" | "serve" => return None,
        "help" | "--help" | "-h" => { print!("{}", help_text()); 0 }
        "version" | "--version" | "-V" => { println!("v{}", VERSION); 0 }
        "status" => status_cmd(),
        "stop" => stop_cmd(),
        "restart" => restart_cmd(),
        "log" | "logs" => log_cmd(&rest),
        "update" => update_cmd().await,
        "rollback" => rollback_cmd(),
        "doctor" => doctor_cmd(),
        other => {
            eprintln!("{} perintah tidak dikenal: {}\n", bad("GAGAL:"), clean(other));
            eprint!("{}", help_text());
            2
        }
    };
    Some(code)
}

// ---------- util dasar ----------
fn random_hex(nbytes: usize) -> String { hex_bytes(&urandom_bytes(nbytes)) }
fn canonical_string(p: &Path) -> Option<String> {
    std::fs::canonicalize(p).ok().map(|c| c.to_string_lossy().into_owned())
}
fn canonical_data_dir() -> Result<String, String> {
    canonical_string(Path::new(&data_dir()))
        .ok_or_else(|| format!("DATA_DIR {} tidak ada/tidak bisa di-canonicalize", data_dir()))
}
fn canonical_data_dir_in(dir: &str) -> Result<String, String> {
    canonical_string(Path::new(dir))
        .ok_or_else(|| format!("DATA_DIR {} tidak ada/tidak bisa di-canonicalize", dir))
}
fn fsync_dir(dir: &Path) {
    if let Ok(f) = std::fs::File::open(dir) { let _ = f.sync_all(); }
}
fn ensure_data_dir() -> Result<PathBuf, String> {
    let dir = PathBuf::from(data_dir());
    let existed = dir.exists();
    std::fs::create_dir_all(&dir).map_err(|e| format!("buat DATA_DIR {}: {}", dir.display(), e))?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

/// Tulis bytes ke file tmp unik di `dir` (O_EXCL + O_NOFOLLOW, mode sejak
/// dibuat), fsync file dan direktori. Mengembalikan path tmp; pemanggil
/// rename ke tujuan. Tmp tidak pernah mengikuti symlink.
fn write_tmp_unique(dir: &Path, prefix: &str, bytes: &[u8], mode: u32) -> Result<PathBuf, String> {
    for _ in 0..16 {
        let tmp = dir.join(format!(".{}.tmp.{}.{}", prefix, std::process::id(), random_hex(8)));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode).custom_flags(O_NOFOLLOW);
        }
        match opts.open(&tmp) {
            Ok(mut f) => {
                let r = f.write_all(bytes).and_then(|_| f.sync_all());
                if let Err(e) = r {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("tulis {}: {}", tmp.display(), e));
                }
                drop(f);
                fsync_dir(dir);
                return Ok(tmp);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("buat tmp di {}: {}", dir.display(), e)),
        }
    }
    Err(format!("tidak bisa membuat file tmp unik di {}", dir.display()))
}
fn rename_fsync(tmp: &Path, dest: &Path) -> Result<(), String> {
    std::fs::rename(tmp, dest)
        .map_err(|e| format!("rename {} -> {}: {}", tmp.display(), dest.display(), e))?;
    if let Some(parent) = dest.parent() { fsync_dir(parent); }
    Ok(())
}
/// Tulis file atomik: tmp unik O_EXCL di direktori tujuan + fsync + rename
/// + fsync direktori. Tujuan symlink diganti link-nya, tidak diikuti.
fn atomic_write_file(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let dir = dest.parent().ok_or_else(|| format!("path tanpa direktori: {}", dest.display()))?;
    let prefix = dest.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = write_tmp_unique(dir, &prefix, bytes, mode)?;
    if let Err(e) = rename_fsync(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
/// Salin file reguler (bukan symlink) ke tmp unik ter-stage di `dir`.
fn stage_copy(src: &Path, dir: &Path, prefix: &str, mode: u32) -> Result<PathBuf, String> {
    let meta = std::fs::symlink_metadata(src)
        .map_err(|e| format!("stat {}: {}", src.display(), e))?;
    if !meta.is_file() {
        return Err(format!("{} bukan file reguler (symlink/direktori ditolak)", src.display()));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(O_NOFOLLOW);
    }
    let mut input = opts.open(src).map_err(|e| format!("buka {}: {}", src.display(), e))?;
    for _ in 0..16 {
        let tmp = dir.join(format!(".{}.tmp.{}.{}", prefix, std::process::id(), random_hex(8)));
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(mode).custom_flags(O_NOFOLLOW);
        }
        match o.open(&tmp) {
            Ok(mut out) => {
                let r = std::io::copy(&mut input, &mut out).and_then(|_| out.sync_all());
                if let Err(e) = r {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(format!("salin {}: {}", src.display(), e));
                }
                drop(out);
                fsync_dir(dir);
                return Ok(tmp);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // input sudah terbaca sebagian hanya bila open tmp gagal
                // sesudah copy; di sini belum, aman coba lagi.
                continue;
            }
            Err(e) => return Err(format!("buat tmp di {}: {}", dir.display(), e)),
        }
    }
    Err(format!("tidak bisa membuat file tmp unik di {}", dir.display()))
}
fn sha256_file(path: &Path) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("stat {}: {}", path.display(), e))?;
    if !meta.is_file() { return Err(format!("{} bukan file reguler", path.display())); }
    if meta.len() > 128 * 1024 * 1024 {
        return Err(format!("{} terlalu besar untuk di-hash ({} byte)", path.display(), meta.len()));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("baca {}: {}", path.display(), e))?;
    Ok(hex_bytes(&sha256(&bytes)))
}
/// Hash image proses berjalan (/proc/<pid>/exe atau /proc/self/exe).
/// Ini inode yang benar-benar dieksekusi, bukan file di disk yang
/// mungkin sudah diganti rename sesudah proses start. None = tidak
/// terbaca (proses mati/permission/terlalu besar).
fn process_image_sha256(pid: Option<u32>) -> Option<String> {
    let path = match pid {
        Some(p) => format!("/proc/{}/exe", p),
        None => "/proc/self/exe".to_string(),
    };
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 128 * 1024 * 1024 { return None; }
    let bytes = std::fs::read(&path).ok()?;
    if bytes.len() as u64 != meta.len() { return None; }
    Some(hex_bytes(&sha256(&bytes)))
}

// ---------- /proc ----------
/// Parse /proc/<pid>/stat: (state, start_time field 22 sebagai string).
fn parse_proc_stat(text: &str) -> Option<(char, String)> {
    let rest = text.rsplit(") ").next()?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // fields[0] = field 3 (state); start_time field 22 = fields[19].
    let state = fields.first()?.chars().next()?;
    let start = fields.get(19)?;
    if start.is_empty() || !start.bytes().all(|b| b.is_ascii_digit()) { return None; }
    Some((state, start.to_string()))
}
fn proc_info(pid: u32) -> Option<(char, String)> {
    parse_proc_stat(&std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?)
}
#[cfg(test)]
fn process_alive(pid: u32) -> bool {
    match proc_info(pid) {
        Some((state, _)) => state != 'Z' && state != 'X' && state != 'x',
        None => false,
    }
}
fn own_start_time() -> Option<String> { proc_info(std::process::id()).map(|(_, s)| s) }
fn own_exe_canonical() -> Option<String> {
    canonical_string(&std::env::current_exe().ok()?)
}
/// Path exe proses dari /proc/<pid>/exe, suffix " (deleted)" dibuang
/// (binary lama yang file-nya sudah diganti rename saat berjalan).
fn proc_exe_string(pid: u32) -> Option<String> {
    let p = std::fs::read_link(format!("/proc/{}/exe", pid)).ok()?;
    let s = p.to_string_lossy().into_owned();
    Some(s.strip_suffix(" (deleted)").map(|x| x.to_string()).unwrap_or(s))
}
fn proc_argv(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
    if bytes.is_empty() { return None; }
    let mut parts: Vec<&[u8]> = bytes.split(|c| *c == 0).collect();
    if parts.last().map(|p| p.is_empty()).unwrap_or(false) { parts.pop(); }
    let mut out = Vec::new();
    for p in parts { out.push(String::from_utf8(p.to_vec()).ok()?); }
    if out.is_empty() || out[0].is_empty() { return None; }
    Some(out)
}
/// Bentuk argv server persis: [argv0] atau [argv0, "serve"]. Lainnya tolak,
/// termasuk "start" dan argumen kosong tambahan.
fn argv_shape_ok(argv: &[String]) -> bool {
    match argv.len() {
        1 => true,
        2 => argv[1] == "serve",
        _ => false,
    }
}
/// argv0 harus resolve ke exe yang sama. Path (mengandung '/') di-
/// canonicalize (relatif terhadap cwd proses bila perlu); nama polos
/// (dijalankan lewat PATH) harus sama basename-nya dengan exe terverifikasi
/// /proc/<pid>/exe.
fn argv0_matches(argv0: &str, exe: &str, pid: u32) -> bool {
    if argv0.is_empty() || argv0.chars().any(|c| c.is_control()) { return false; }
    if argv0.contains('/') {
        let p = Path::new(argv0);
        let abs = if p.is_absolute() { p.to_path_buf() } else {
            match std::fs::read_link(format!("/proc/{}/cwd", pid)) {
                Ok(cwd) => cwd.join(p),
                Err(_) => return false,
            }
        };
        match canonical_string(&abs) {
            Some(c) => c == exe,
            // File exe sudah diganti/dihapus: path absolut harus persis sama.
            None => abs.to_string_lossy() == exe,
        }
    } else {
        Path::new(exe).file_name().map(|n| n.to_string_lossy() == argv0).unwrap_or(false)
    }
}
/// Parse inode LISTEN dari teks /proc/net/tcp atau tcp6. SEMUA alamat
/// lokal dihitung (127.0.0.1, 0.0.0.0, ::1, ::, alamat spesifik): listener
/// asing IPv6/wildcard di port yang sama tidak boleh lolos dari cek
/// kepemilikan socket target.
fn parse_listening_inodes(text: &str, port_num: u16) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 || f[3] != "0A" { continue; }
        let mut it = f[1].split(':');
        let (ip, phex) = match (it.next(), it.next()) { (Some(a), Some(b)) => (a, b), _ => continue };
        // Alamat hex: 8 digit IPv4 atau 32 digit IPv6.
        if !(ip.len() == 8 || ip.len() == 32)
            || !ip.bytes().all(|b| b.is_ascii_hexdigit()) { continue; }
        if u16::from_str_radix(phex, 16).ok() != Some(port_num) { continue; }
        if f[9].is_empty() || !f[9].bytes().all(|b| b.is_ascii_digit()) { continue; }
        out.push(f[9].to_string());
    }
    out
}
fn listening_inodes(port_num: u16) -> Vec<String> {
    let mut out = Vec::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            out.extend(parse_listening_inodes(&text, port_num));
        }
    }
    out.sort();
    out.dedup();
    out
}
fn port_has_listener(port_num: u16) -> bool { !listening_inodes(port_num).is_empty() }
/// Semua listener port dimiliki fd pid, dan minimal satu listener ada.
fn socket_owned_by(pid: u32, port_num: u16) -> bool {
    let inodes = listening_inodes(port_num);
    if inodes.is_empty() { return false; }
    let mut owned: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(format!("/proc/{}/fd", pid)) {
        for e in entries.flatten() {
            if let Ok(target) = std::fs::read_link(e.path()) {
                let t = target.to_string_lossy();
                if let Some(inode) = t.strip_prefix("socket:[").and_then(|x| x.strip_suffix(']')) {
                    owned.push(inode.to_string());
                }
            }
        }
    }
    inodes.iter().all(|i| owned.contains(i))
}

// ---------- pidfile ----------
#[derive(Clone, Debug, PartialEq)]
struct Pidfile {
    pid: u32,
    port: u16,
    data_dir: Option<String>, // None = format lama
    exe: Option<String>,      // None = format lama
    start_time: Option<String>,
    version: Option<String>,
    legacy: bool,
}
fn parse_semver_exact(v: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 { return None; }
    let mut out = [0u64; 3];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) { return None; }
        if p.len() > 1 && p.starts_with('0') { return None; } // leading zero bukan semver
        out[i] = p.parse().ok()?;
    }
    Some((out[0], out[1], out[2]))
}
/// Semver persis saja di seluruh CLI: tanpa awalan v, tanpa trim spasi,
/// tanpa prerelease, tanpa leading zero. (0,9,0) = batas format baru
/// pidfile/challenge; di bawah itu binary legacy.
fn is_legacy_version(v: &str) -> bool {
    parse_semver_exact(v).map(|p| p < (0, 9, 0)).unwrap_or(false)
}
fn parse_u32_exact(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())
        || (s.len() > 1 && s.starts_with('0')) { return None; }
    s.parse().ok()
}
fn parse_pidfile_text(text: &str) -> Result<Pidfile, String> {
    let t = text.trim_end_matches(['\n', '\r']);
    if t.contains('\n') || t.contains('\r') {
        return Err("pidfile harus satu baris".into());
    }
    let t = t.trim();
    if t.starts_with('{') {
        let v: Value = serde_json::from_str(t).map_err(|e| format!("pidfile JSON tidak valid: {}", e))?;
        let obj = v.as_object().ok_or("pidfile bukan objek JSON")?;
        let want = ["pid", "port", "data_dir", "exe", "start_time", "version"];
        if obj.len() != want.len() || !want.iter().all(|k| obj.contains_key(*k)) {
            return Err("pidfile JSON field tidak persis {pid,port,data_dir,exe,start_time,version}".into());
        }
        let pid = obj["pid"].as_u64().filter(|n| *n >= 1 && *n <= u32::MAX as u64)
            .ok_or("pidfile pid tidak valid")? as u32;
        let port_num = obj["port"].as_u64().filter(|n| (1..=65535).contains(n))
            .ok_or("pidfile port tidak valid")? as u16;
        let data = obj["data_dir"].as_str()
            .filter(|s| s.starts_with('/') && !s.chars().any(|c| c.is_control() || is_bidi_control(c)))
            .ok_or("pidfile data_dir tidak valid")?.to_string();
        let exe = obj["exe"].as_str()
            .filter(|s| s.starts_with('/') && !s.chars().any(|c| c.is_control() || is_bidi_control(c)))
            .ok_or("pidfile exe tidak valid")?.to_string();
        // Kontrak shell/Rust: start_time boleh string digit atau angka JSON.
        let start = match &obj["start_time"] {
            Value::String(s) if !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && !(s.len() > 1 && s.starts_with('0')) => s.clone(),
            Value::Number(n) => n.as_u64().map(|v| v.to_string())
                .ok_or("pidfile start_time tidak valid")?,
            _ => return Err("pidfile start_time tidak valid".into()),
        };
        let version = obj["version"].as_str().filter(|s| parse_semver_exact(s).is_some())
            .ok_or("pidfile version tidak valid")?.to_string();
        Ok(Pidfile { pid, port: port_num, data_dir: Some(data), exe: Some(exe),
                     start_time: Some(start), version: Some(version), legacy: false })
    } else {
        // Format lama server 0.6.0: persis "pid port".
        let parts: Vec<&str> = t.split_whitespace().collect();
        if parts.len() != 2 { return Err("pidfile format tidak dikenal".into()); }
        let pid: u32 = parse_u32_exact(parts[0]).ok_or("pidfile lama pid tidak valid")?;
        let port_num: u16 = parse_u32_exact(parts[1])
            .filter(|n| (1..=65535).contains(n))
            .ok_or("pidfile lama port tidak valid")? as u16;
        if pid == 0 || port_num == 0 { return Err("pidfile lama pid/port nol".into()); }
        Ok(Pidfile { pid, port: port_num, data_dir: None, exe: None,
                     start_time: None, version: None, legacy: true })
    }
}
fn read_pidfile_at(dir: &str) -> Result<Option<Pidfile>, String> {
    let path = Path::new(dir).join("server.pid");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat pidfile {}: {}", path.display(), e)),
    };
    if !meta.is_file() {
        return Err(format!("pidfile {} bukan file reguler (symlink ditolak)", path.display()));
    }
    if meta.len() > 8192 { return Err("pidfile terlalu besar".into()); }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("baca pidfile {}: {}", path.display(), e))?;
    parse_pidfile_text(&text).map(Some)
}
fn pidfile_env_mismatch(pf: &Pidfile, port_num: u16, data_canonical: &str) -> Option<String> {
    if pf.port != port_num {
        return Some(format!(
            "pidfile di DATA_DIR ini milik server port {}, bukan PORT {} yang dipilih. \
             Samakan PORT/DATA_DIR dengan server yang dimaksud; tidak ada proses yang disentuh.",
            pf.port, port_num));
    }
    if let Some(d) = &pf.data_dir {
        if d != data_canonical {
            return Some(format!(
                "pidfile data_dir {} tidak cocok dengan DATA_DIR terpilih {}. \
                 Samakan DATA_DIR; tidak ada proses yang disentuh.", clean(d), clean(data_canonical)));
        }
    }
    None
}
pub fn write_pidfile() {
    let dir = match ensure_data_dir() { Ok(d) => d, Err(e) => {
        eprintln!("[pidfile] {}", clean(&e)); return; } };
    let (Some(data), Some(exe), Some(start)) =
        (canonical_string(&dir), own_exe_canonical(), own_start_time()) else {
        eprintln!("[pidfile] gagal menentukan identitas proses sendiri");
        return;
    };
    let body = json!({
        "pid": std::process::id(), "port": port(), "data_dir": data,
        "exe": exe, "start_time": start, "version": VERSION,
    }).to_string() + "\n";
    if let Err(e) = atomic_write_file(&pid_path(), body.as_bytes(), 0o600) {
        eprintln!("[pidfile] {}", clean(&e));
    }
}
pub fn remove_pidfile_if_own() {
    let own = std::process::id();
    if let Ok(Some(pf)) = read_pidfile_at(&data_dir()) {
        if pf.pid == own
            && pf.start_time.is_some()
            && pf.start_time == own_start_time() {
            let _ = std::fs::remove_file(pid_path());
            if let Some(parent) = pid_path().parent() { fsync_dir(parent); }
        }
    }
}

// ---------- operation lock bersama shell/Rust ----------
// Protokol: mkdir DATA_DIR/.operation.lock atomik; owner.json di dalamnya
// {pid,start_time,exe,op,created,token}. Shell wajib menulis exe =
// canonical /proc/$$/exe dan start_time field 22 supaya identitas cocok.
#[derive(Clone, Debug)]
struct LockOwner {
    pid: u32, start_time: String, exe: String, op: String,
    created: i64, token: String,
}
fn lock_dir_in(dir: &str) -> PathBuf { Path::new(dir).join(".operation.lock") }
fn read_lock_owner(lock_dir: &Path) -> Option<LockOwner> {
    let path = lock_dir.join("owner.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 8192 { return None; }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    // Kontrak shell/Rust: start_time (dan created/pid) boleh string digit
    // atau angka JSON; shell menulis angka, Rust menulis string.
    let num_str = |val: &Value| -> Option<String> {
        match val {
            Value::String(s) if !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && !(s.len() > 1 && s.starts_with('0')) => Some(s.clone()),
            Value::Number(n) => n.as_u64().map(|x| x.to_string()),
            _ => None,
        }
    };
    Some(LockOwner {
        pid: num_str(&v["pid"])?.parse::<u32>().ok().filter(|n| *n >= 1)?,
        start_time: num_str(&v["start_time"])?,
        exe: v["exe"].as_str()
            .filter(|s| s.starts_with('/')
                && !s.chars().any(|c| c.is_control() || is_bidi_control(c)))?.to_string(),
        op: v["op"].as_str().filter(|s| !s.is_empty() && s.len() <= 64
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))?.to_string(),
        created: match &v["created"] {
            Value::Number(n) => n.as_i64()?,
            Value::String(s) => s.parse::<i64>().ok()?,
            _ => return None,
        },
        token: v["token"].as_str()
            .filter(|s| s.len() >= 16 && s.len() <= 128
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))?.to_string(),
    })
}
/// Identitas owner persis: token+pid+start_time (+exe/op/created).
/// Token saja tidak cukup: supervisor takeover memakai token yang sama
/// dengan pid/start berbeda dan tidak boleh direbut/dianggap stale lama.
fn lock_owner_same(a: &LockOwner, b: &LockOwner) -> bool {
    ct_eq(&a.token, &b.token) && a.pid == b.pid && a.start_time == b.start_time
        && a.exe == b.exe && a.op == b.op && a.created == b.created
}
fn lock_owner_is_self(owner: &LockOwner, token: &str) -> bool {
    ct_eq(&owner.token, token) && owner.pid == std::process::id()
        && Some(owner.start_time.as_str()) == own_start_time().as_deref()
}
/// Kembalikan lock dir yang terlanjur di-rename ke tempatnya. Menunggu
/// sebentar bila lock baru sempat dibuat di celah race; tidak pernah
/// menimpa lock yang ada.
fn restore_lock_dir(moved: &Path, lock_dir: &Path, tries: u32) -> bool {
    for i in 0..tries.max(1) {
        if !lock_dir.exists() && std::fs::rename(moved, lock_dir).is_ok() {
            if let Some(parent) = lock_dir.parent() { fsync_dir(parent); }
            return true;
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    false
}
fn write_lock_owner(lock_dir: &Path, owner: &LockOwner) -> Result<(), String> {
    let body = json!({
        "pid": owner.pid, "start_time": owner.start_time, "exe": owner.exe,
        "op": owner.op, "created": owner.created, "token": owner.token,
    }).to_string() + "\n";
    atomic_write_file(&lock_dir.join("owner.json"), body.as_bytes(), 0o600)
}
#[derive(PartialEq, Debug)]
enum LockDecision { Held, Stale, UnreadableYoung, UnreadableOld }
/// Keputusan murni atas owner lock. `proc` = (state,start_time,exe) proses
/// owner saat ini bila ada. Owner hidup identitas cocok = Held. Owner mati
/// atau start/exe mismatch (PID reuse) = Stale. Owner tak terbaca hanya
/// boleh direbut bila lock cukup tua (pemilik mungkin baru mkdir dan belum
/// menulis owner.json).
fn lock_decision(owner: Option<&LockOwner>, proc: Option<&(char, String, String)>,
                 lock_age_secs: u64) -> LockDecision {
    match owner {
        None => if lock_age_secs >= 30 { LockDecision::UnreadableOld }
                else { LockDecision::UnreadableYoung },
        Some(o) => match proc {
            Some((state, start, exe)) if *state != 'Z' && *state != 'X'
                && *start == o.start_time && *exe == o.exe => LockDecision::Held,
            _ => LockDecision::Stale,
        },
    }
}
fn lock_owner_proc(owner: &LockOwner) -> Option<(char, String, String)> {
    let (state, start) = proc_info(owner.pid)?;
    let exe = proc_exe_string(owner.pid).unwrap_or_default();
    Some((state, start, exe))
}
fn lock_age_secs(lock_dir: &Path) -> u64 {
    std::fs::symlink_metadata(lock_dir).and_then(|m| m.modified()).ok()
        .and_then(|t| t.elapsed().ok()).map(|d| d.as_secs()).unwrap_or(0)
}

pub struct OperationLock {
    dir: String,
    token: String,
}
impl OperationLock {
    pub fn token(&self) -> &str { &self.token }
}
/// Token lock untuk diteruskan ke supervisor (argumen lock_token).
#[allow(dead_code)]
pub fn operation_lock_token(lock: &OperationLock) -> String { lock.token.clone() }
impl Drop for OperationLock {
    fn drop(&mut self) {
        // Hanya hapus lock milik proses ini sendiri (token+pid+start).
        // Sesudah supervisor/server takeover (token sama, pid beda) drop
        // pemilik lama tidak boleh mencabut lock pemilik baru: pre-check
        // membuat kasus normal itu tidak menyentuh lock sama sekali.
        let lock_dir = lock_dir_in(&self.dir);
        match read_lock_owner(&lock_dir) {
            Some(owner) if lock_owner_is_self(&owner, &self.token) => {}
            _ => return,
        }
        // TOCTOU diminimalkan: rename ke nama unik (atomik, satu pemenang),
        // verifikasi owner yang benar-benar terpindah, hapus hanya bila
        // masih milik kita; bila ternyata milik orang lain, kembalikan.
        let trash = Path::new(&self.dir).join(format!(
            ".operation.lock.drop.{}.{}", std::process::id(), random_hex(8)));
        if std::fs::rename(&lock_dir, &trash).is_err() { return; }
        let ours = read_lock_owner(&trash)
            .map(|o| lock_owner_is_self(&o, &self.token)).unwrap_or(false);
        if ours {
            let _ = std::fs::remove_dir_all(&trash);
            fsync_dir(Path::new(&self.dir));
        } else {
            restore_lock_dir(&trash, &lock_dir, 20);
        }
    }
}
pub fn acquire_operation_lock(op: &str) -> Result<OperationLock, String> {
    ensure_data_dir()?;
    acquire_operation_lock_in(&data_dir(), op, 3000)
}
fn acquire_operation_lock_in(dir: &str, op: &str, grace_ms: u64) -> Result<OperationLock, String> {
    if op.is_empty() || op.len() > 64
        || !op.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("nama operasi lock tidak valid: {:?}", op));
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("buat DATA_DIR {}: {}", dir, e))?;
    let lock_dir = lock_dir_in(dir);
    let token = random_hex(16);
    for _attempt in 0..8 {
        match std::fs::create_dir(&lock_dir) {
            Ok(()) => {
                #[cfg(unix)]
                { use std::os::unix::fs::PermissionsExt;
                  let _ = std::fs::set_permissions(&lock_dir,
                      std::fs::Permissions::from_mode(0o700)); }
                let owner = LockOwner {
                    pid: std::process::id(),
                    start_time: own_start_time().unwrap_or_else(|| "0".into()),
                    exe: own_exe_canonical().unwrap_or_else(|| "/unknown".into()),
                    op: op.to_string(), created: now_secs(), token: token.clone(),
                };
                if let Err(e) = write_lock_owner(&lock_dir, &owner) {
                    let _ = std::fs::remove_dir(&lock_dir);
                    return Err(e);
                }
                fsync_dir(Path::new(dir));
                return Ok(OperationLock { dir: dir.to_string(), token });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("buat operation lock {}: {}", lock_dir.display(), e)),
        }
        // Lock ada. Tentukan held/stale; beri masa tenggang supaya
        // supervisor yang sedang takeover (owner lama baru mati) sempat
        // mengganti owner sebelum lock dianggap stale dan direbut.
        let observed = read_lock_owner(&lock_dir);
        let decision = lock_decision(observed.as_ref(),
            observed.as_ref().and_then(lock_owner_proc).as_ref(), lock_age_secs(&lock_dir));
        match decision {
            LockDecision::Held => {
                let o = observed.unwrap();
                return Err(format!(
                    "operasi '{}' sedang berjalan (pid {}). Tunggu selesai, lalu coba lagi.",
                    o.op, o.pid));
            }
            LockDecision::UnreadableYoung => {
                return Err("operation lock ada tapi owner belum terbaca (operasi lain baru mulai?). \
                            Tunggu sebentar, lalu coba lagi.".into());
            }
            LockDecision::Stale | LockDecision::UnreadableOld => {
                if decision == LockDecision::Stale && grace_ms > 0 {
                    let deadline = Instant::now() + std::time::Duration::from_millis(grace_ms);
                    let mut changed = false;
                    while Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        let now_owner = read_lock_owner(&lock_dir);
                        let same = match (&observed, &now_owner) {
                            (Some(a), Some(b)) => lock_owner_same(a, b),
                            (None, None) => true,
                            _ => false,
                        };
                        if !same { changed = true; break; }
                    }
                    if changed { continue; } // owner berganti: nilai ulang
                }
                // Re-cek sesaat sebelum rebut: owner harus masih persis
                // yang diamati dan masih stale. Supervisor yang baru
                // takeover (token sama, pid/start baru, hidup) membatalkan
                // rebut dan dinilai ulang sebagai Held.
                let fresh = read_lock_owner(&lock_dir);
                let still_same = match (&observed, &fresh) {
                    (Some(a), Some(b)) => lock_owner_same(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if !still_same { continue; }
                if let Some(o) = &fresh {
                    if lock_decision(Some(o), lock_owner_proc(o).as_ref(),
                                     lock_age_secs(&lock_dir)) == LockDecision::Held {
                        continue;
                    }
                }
                // Rebut anti-race: rename lock dir ke nama unik; hanya satu
                // perebut yang menang rename, yang lain melihat lock baru.
                let stale = Path::new(dir).join(format!(
                    ".operation.lock.stale.{}.{}", std::process::id(), random_hex(8)));
                match std::fs::rename(&lock_dir, &stale) {
                    Ok(()) => {
                        // Verifikasi yang terpindah benar lock stale yang
                        // diamati (token+pid+start+exe+op+created), bukan
                        // lock segar/supervisor takeover token-sama yang
                        // baru masuk di celah race.
                        let moved = read_lock_owner(&stale);
                        let same = match (&observed, &moved) {
                            (Some(a), Some(b)) => lock_owner_same(a, b),
                            (None, None) => true,
                            _ => false,
                        };
                        let moved_held = moved.as_ref().map(|o| {
                            lock_decision(Some(o), lock_owner_proc(o).as_ref(),
                                          lock_age_secs(&stale)) == LockDecision::Held
                        }).unwrap_or(false);
                        if !same || moved_held {
                            // Kembalikan dan nilai ulang; operasi pemilik
                            // sah tidak boleh diganggu/direbut.
                            if restore_lock_dir(&stale, &lock_dir, 25) {
                                continue;
                            }
                            return Err("operation lock berganti pemilik saat direbut; \
                                        coba lagi sebentar.".into());
                        }
                        if std::fs::symlink_metadata(&stale)
                            .map(|m| m.is_dir()).unwrap_or(false) {
                            let _ = std::fs::remove_dir_all(&stale);
                        } else {
                            let _ = std::fs::remove_file(&stale);
                        }
                        fsync_dir(Path::new(dir));
                        continue; // coba mkdir lagi
                    }
                    Err(_) => continue, // perebut lain menang; nilai ulang
                }
            }
        }
    }
    Err("operation lock tidak bisa diperoleh (persaingan berulang); coba lagi.".into())
}
/// Supervisor mengambil alih lock yang sudah ada: token harus cocok, lalu
/// owner diganti menjadi proses supervisor (token tetap sama).
/// Server mengadopsi lock yang dipegang CLI update: token dari header
/// terautentikasi harus cocok persis, owner diganti proses server.
pub fn adopt_operation_lock(token: &str, op: &str) -> Result<OperationLock, String> {
    if token.len() < 16 || token.len() > 128
        || !token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("token operation lock tidak valid".into());
    }
    ensure_data_dir()?;
    takeover_operation_lock(&data_dir(), token, op)
}
fn takeover_operation_lock(dir: &str, token: &str, op: &str) -> Result<OperationLock, String> {
    let lock_dir = lock_dir_in(dir);
    let owner = read_lock_owner(&lock_dir)
        .ok_or("operation lock tidak ada/owner tidak terbaca; supervisor menolak lanjut")?;
    if !ct_eq(&owner.token, token) {
        return Err("token operation lock tidak cocok; supervisor menolak lanjut".into());
    }
    let mine = LockOwner {
        pid: std::process::id(),
        start_time: own_start_time().unwrap_or_else(|| "0".into()),
        exe: own_exe_canonical().unwrap_or_else(|| "/unknown".into()),
        op: op.to_string(), created: now_secs(), token: token.to_string(),
    };
    write_lock_owner(&lock_dir, &mine)?;
    // Verifikasi owner yang tertulis benar kita (token+pid+start); bila
    // takeover lain token-sama menimpa di celah race, jangan klaim lock.
    match read_lock_owner(&lock_dir) {
        Some(o) if lock_owner_same(&o, &mine) => {}
        _ => return Err("operation lock berubah saat takeover; menolak lanjut".into()),
    }
    Ok(OperationLock { dir: dir.to_string(), token: token.to_string() })
}

/// Lepas guard lama (mungkin phantom: server sudah adopt lalu melepas
/// lock, owner bukan lagi kita) lalu acquire lock segar sebelum operasi
/// restart. Guard phantom tidak dihitung sebagai lock. Gagal reacquire =
/// Err dan pemanggil TIDAK boleh restart/stop/start.
fn reacquire_fresh_lock_in(existing: Option<OperationLock>, dir: &str, op: &str,
                           grace_ms: u64, attempts: u32)
    -> Result<OperationLock, String> {
    drop(existing);
    let mut last = String::from("operation lock tidak bisa diperoleh");
    for i in 0..attempts.max(1) {
        match acquire_operation_lock_in(dir, op, grace_ms) {
            Ok(lock) => return Ok(lock),
            Err(e) => {
                last = e;
                if i + 1 < attempts {
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            }
        }
    }
    Err(format!("tidak bisa memperoleh operation lock segar untuk restart: {}. \
                 Restart dibatalkan, server tidak disentuh.", last))
}
#[allow(dead_code)] // dipakai jalur restart lama; dipertahankan teruji
fn reacquire_fresh_lock(existing: OperationLock, op: &str)
    -> Result<OperationLock, String> {
    reacquire_fresh_lock_in(Some(existing), &data_dir(), op, 1000, 15)
}

// ---------- identitas server target ----------
#[derive(Clone, Debug)]
struct Target {
    pid: u32,
    port: u16,
    data_dir: String,       // canonical DATA_DIR terpilih
    exe: String,            // canonical exe server berjalan
    start_time: String,     // terverifikasi /proc (format lama: hasil amatan)
    version: Option<String>, // None = server lama
    legacy: bool,
}
enum TargetState {
    NoServer { stale: Option<Pidfile> },
    Running(Target),
}
/// Satu-satunya jalan menentukan server target: pidfile di DATA_DIR
/// terpilih + verifikasi proses/socket. Error = identitas tidak cocok,
/// pendengar asing, atau PID reuse; pemanggil tidak boleh mengirim key
/// atau membunuh apa pun dalam keadaan error.
fn target_state() -> Result<TargetState, String> { target_state_in(&data_dir(), port()) }
fn target_state_in(dir: &str, port_num: u16) -> Result<TargetState, String> {
    let pf = match read_pidfile_at(dir)? {
        Some(pf) => pf,
        None => {
            if port_has_listener(port_num) {
                return Err(format!(
                    "ada pendengar asing di 127.0.0.1:{} tapi tidak ada pidfile di DATA_DIR {}. \
                     Itu bukan server instance ini (PORT/DATA_DIR salah?) — tidak disentuh.",
                    port_num, clean(dir)));
            }
            return Ok(TargetState::NoServer { stale: None });
        }
    };
    let data_canonical = canonical_data_dir_in(dir)?;
    if let Some(m) = pidfile_env_mismatch(&pf, port_num, &data_canonical) {
        return Err(m);
    }
    if pf.pid == std::process::id() {
        return Err("pidfile menunjuk proses CLI ini sendiri; identitas tidak valid, tidak disentuh.".into());
    }
    let (state, start) = match proc_info(pf.pid) {
        Some(v) => v,
        None => {
            if port_has_listener(port_num) {
                return Err(format!(
                    "pidfile pid {} sudah mati tapi port {} masih didengarkan proses lain. \
                     Pendengar asing tidak disentuh.", pf.pid, port_num));
            }
            return Ok(TargetState::NoServer { stale: Some(pf) });
        }
    };
    if state == 'Z' || state == 'X' || state == 'x' {
        if port_has_listener(port_num) {
            return Err(format!(
                "pidfile pid {} zombie tapi port {} masih didengarkan proses lain. \
                 Pendengar asing tidak disentuh.", pf.pid, port_num));
        }
        return Ok(TargetState::NoServer { stale: Some(pf) });
    }
    if let Some(want) = &pf.start_time {
        if *want != start {
            return Err(format!(
                "PID {} sudah dipakai ulang proses lain (start_time pidfile {} != /proc {}). \
                 Server lama sudah mati; proses baru tidak disentuh.", pf.pid, want, start));
        }
    }
    let proc_exe = proc_exe_string(pf.pid)
        .ok_or_else(|| format!("tidak bisa membaca /proc/{}/exe; identitas tidak terverifikasi", pf.pid))?;
    let exe = if pf.legacy {
        let base = Path::new(&proc_exe).file_name()
            .map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if base != "nekorouter" && base != "nekorouter-termux" && base != "router9-termux" {
            return Err(format!(
                "pidfile lama pid {} exe-nya {} bukan gateway; tidak disentuh.",
                pf.pid, clean(&proc_exe)));
        }
        proc_exe.clone()
    } else {
        let want = pf.exe.clone().unwrap();
        if proc_exe != want {
            return Err(format!(
                "exe pid {} ({}) tidak cocok pidfile ({}); tidak disentuh.",
                pf.pid, clean(&proc_exe), clean(&want)));
        }
        want
    };
    let argv = proc_argv(pf.pid)
        .ok_or_else(|| format!("tidak bisa membaca cmdline pid {}; identitas tidak terverifikasi", pf.pid))?;
    if !argv_shape_ok(&argv) || !argv0_matches(&argv[0], &exe, pf.pid) {
        return Err(format!(
            "argv pid {} bukan server persis (tanpa argumen/serve): {:?}; tidak disentuh.",
            pf.pid, clean(&argv.join(" "))));
    }
    if !socket_owned_by(pf.pid, port_num) {
        return Err(format!(
            "socket 127.0.0.1:{} tidak dimiliki pid {} (pendengar asing atau server belum bind). \
             Key tidak dikirim, proses tidak dibunuh.", port_num, pf.pid));
    }
    Ok(TargetState::Running(Target {
        pid: pf.pid, port: port_num, data_dir: data_canonical, exe,
        start_time: start, version: pf.version.clone(), legacy: pf.legacy,
    }))
}
fn remove_stale_pidfile(dir: &str, stale: &Pidfile) {
    if let Ok(Some(now)) = read_pidfile_at(dir) {
        if now.pid == stale.pid && now.port == stale.port
            && now.start_time == stale.start_time {
            let _ = std::fs::remove_file(Path::new(dir).join("server.pid"));
            fsync_dir(Path::new(dir));
        }
    }
}
fn remove_pidfile_if_target(dir: &str, target: &Target) {
    if let Ok(Some(now)) = read_pidfile_at(dir) {
        let same = now.pid == target.pid && now.port == target.port
            && (now.start_time.as_deref() == Some(target.start_time.as_str())
                || (target.legacy && now.legacy));
        if same {
            let _ = std::fs::remove_file(Path::new(dir).join("server.pid"));
            fsync_dir(Path::new(dir));
        }
    }
}

/// Cek sebelum serve foreground (dipanggil main sebelum bind/tulis
/// pidfile): pidfile target valid yang masih jalan atau listener asing
/// di port = Err. Pidfile stale boleh lanjut (akan ditimpa write_pidfile).
/// Sengaja TIDAK mengambil operation lock seumur server: stop/restart/
/// update butuh lock itu; ini hanya cek sesaat.
pub fn ensure_no_running_server_for_serve() -> Result<(), String> {
    ensure_no_running_server_for_serve_in(&data_dir(), port())
}
fn ensure_no_running_server_for_serve_in(dir: &str, port_num: u16)
    -> Result<(), String> {
    // Pidfile menunjuk pid kita sendiri = stale hasil PID reuse, bukan
    // server lain; listener asing tetap ditolak di bawah.
    if let Ok(Some(pf)) = read_pidfile_at(dir) {
        if pf.pid == std::process::id() {
            if port_has_listener(port_num) {
                return Err(format!(
                    "port {} sudah didengarkan proses lain; serve dibatalkan, \
                     pendengar asing tidak disentuh.", port_num));
            }
            return Ok(());
        }
    }
    match target_state_in(dir, port_num)? {
        TargetState::Running(t) => Err(format!(
            "server sudah jalan (pid {} v{}) di port {} DATA_DIR {}. \
             Serve kedua dibatalkan; pakai status/stop/restart.",
            t.pid, t.version.as_deref().unwrap_or("lama"), port_num, clean(dir))),
        TargetState::NoServer { .. } => Ok(()),
    }
}

// ---------- HTTP lokal sinkron ----------
fn http_local_port(port_num: u16, method: &str, path: &str, key: Option<&str>,
                   lock_token: Option<&str>, timeout_ms: u64) -> Option<(u16, String)> {
    http_local_port_full(port_num, method, path, key, lock_token, timeout_ms)
        .map(|(status, body, _)| (status, body))
}
/// Retry-After detik integer dari blok header respons (case-insensitive).
/// Bentuk tanggal HTTP tidak dipakai server ini dan diabaikan.
fn parse_retry_after(headers: &str) -> Option<std::time::Duration> {
    for line in headers.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("retry-after") {
                let secs: u64 = value.trim().parse().ok()?;
                return Some(std::time::Duration::from_secs(secs.min(3600)));
            }
        }
    }
    None
}
fn http_local_port_full(port_num: u16, method: &str, path: &str, key: Option<&str>,
                        lock_token: Option<&str>, timeout_ms: u64)
    -> Option<(u16, String, Option<std::time::Duration>)> {
    use std::net::TcpStream;
    let addr = format!("127.0.0.1:{}", port_num);
    let sock: std::net::SocketAddr = addr.parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&sock, std::time::Duration::from_millis(3000)).ok()?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(timeout_ms.max(1000))));
    let mut req = format!("{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", method, path, addr);
    if let Some(k) = key { req.push_str(&format!("Authorization: Bearer {}\r\n", k)); }
    if let Some(t) = lock_token {
        req.push_str(&format!("X-NekoRouter-Operation-Token: {}\r\n", t));
    }
    if method == "POST" { req.push_str("Content-Length: 0\r\n"); }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    let deadline = Instant::now() + std::time::Duration::from_millis(timeout_ms.max(1000));
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() > deadline || buf.len() > 1024 * 1024 { break; }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.push_str(&String::from_utf8_lossy(&chunk[..n])),
            Err(_) => break,
        }
    }
    let status: u16 = buf.split_whitespace().nth(1)?.parse().ok()?;
    let (headers, body) = match buf.split_once("\r\n\r\n") {
        Some((h, b)) => (h, b.to_string()),
        None => (buf.as_str(), String::new()),
    };
    Some((status, body, parse_retry_after(headers)))
}
fn open_db_readonly() -> Option<Connection> { open_db_readonly_in(&data_dir()) }
fn open_db_readonly_in(dir: &str) -> Option<Connection> {
    let path = Path::new(dir).join("data.sqlite");
    if !path.exists() { return None; }
    Connection::open_with_flags(&path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()
}
/// Kandidat key untuk proof: DB dulu, lalu env. Server bisa jalan dengan
/// key dari env yang tidak sama DB (atau sebaliknya); proof dicoba dengan
/// semua kandidat dan key hanya dikirim bila proof cocok salah satu.
fn key_candidates_from(env_key: Option<String>, db_key: Option<String>)
    -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for k in [db_key, env_key].into_iter().flatten() {
        if !k.is_empty() && !out.contains(&k) { out.push(k); }
    }
    out
}
fn local_key_candidates_in(dir: &str) -> Vec<String> {
    let env_key = std::env::var("ROUTER_API_KEY").ok().filter(|k| !k.is_empty());
    let db_key = open_db_readonly_in(dir)
        .and_then(|db| kv_get(&db, "local_api_key"))
        .filter(|s| !s.is_empty());
    key_candidates_from(env_key, db_key)
}

// ---------- health identity / challenge ----------
fn health_proof(key: &str, challenge: &str, pid: u32, version: &str,
                port_num: u16, data_canonical: &str, start_time: &str) -> String {
    let msg = format!("nekorouter-health-v1\n{}\n{}\n{}\n{}\n{}\n{}",
                      challenge, pid, version, port_num, data_canonical, start_time);
    hex_bytes(&hmac_sha256(key.as_bytes(), msg.as_bytes()))
}
fn health_proof_legacy(key: &str, challenge: &str, pid: u32, version: &str,
                port_num: u16, data_canonical: &str, start_time: &str) -> String {
    let msg = format!("nekoroute-health-v1\n{}\n{}\n{}\n{}\n{}\n{}",
                      challenge, pid, version, port_num, data_canonical, start_time);
    hex_bytes(&hmac_sha256(key.as_bytes(), msg.as_bytes()))
}
/// Verifikasi murni respons healthz terhadap identitas pidfile target.
fn verify_health_identity(target: &Target, v: &Value, challenge: &str, key: &str)
    -> Result<(), String> {
    let version = target.version.as_deref().ok_or("server lama tanpa challenge")?;
    if v["ok"].as_bool() != Some(true) { return Err("healthz ok != true".into()); }
    if v["pid"].as_u64() != Some(target.pid as u64) {
        return Err(format!("healthz pid {:?} != pidfile {}", v["pid"], target.pid));
    }
    if v["port"].as_u64() != Some(target.port as u64) {
        return Err(format!("healthz port {:?} != {}", v["port"], target.port));
    }
    if v["version"].as_str() != Some(version) {
        return Err(format!("healthz version {:?} != pidfile {}", v["version"], version));
    }
    if v["data_dir"].as_str() != Some(target.data_dir.as_str()) {
        return Err("healthz data_dir tidak cocok pidfile".into());
    }
    if v["start_time"].as_str() != Some(target.start_time.as_str()) {
        return Err("healthz start_time tidak cocok pidfile".into());
    }
    let proof = v["proof"].as_str().ok_or("healthz tanpa proof")?;
    let expected = health_proof(key, challenge, target.pid, version,
                                target.port, &target.data_dir, &target.start_time);
    // Server sebelum rename memakai prefix proof lama; terima keduanya
    // supaya stop/update/rollback lintas versi tetap terverifikasi.
    let expected_legacy = health_proof_legacy(key, challenge, target.pid, version,
                                target.port, &target.data_dir, &target.start_time);
    if !ct_eq(proof, &expected) && !ct_eq(proof, &expected_legacy) {
        return Err("proof healthz tidak valid (pendengar asing atau key beda); \
                    key tidak dikirim".into());
    }
    Ok(())
}
/// Jeda retry challenge sesudah 429. Retry-After dihormati persis
/// (minimum 100ms anti busy-loop); tanpa header backoff 250ms, 500ms,
/// 1 detik. Total jeda kumulatif maks 3 detik: Retry-After yang tidak
/// muat dalam sisa budget = menyerah (None), bukan retry lebih awal.
fn challenge_429_delay(retry_after: Option<std::time::Duration>, attempt: u32,
                       waited: std::time::Duration)
    -> Option<std::time::Duration> {
    let budget = std::time::Duration::from_secs(3);
    if waited >= budget { return None; }
    let remaining = budget - waited;
    let delay = match retry_after {
        Some(d) => d.max(std::time::Duration::from_millis(100)),
        None => std::time::Duration::from_millis(
            250u64.saturating_mul(1u64 << attempt.min(2)).min(1000)),
    };
    if delay > remaining { None } else { Some(delay) }
}
/// Inti challenge dengan fetch yang bisa diuji. 429 (flood rate-limit)
/// di-retry dengan challenge segar dan jeda singkat total maks ~3 detik
/// sebelum menyerah, supaya spawn sehat tidak dibunuh hanya karena
/// bucket challenge habis. Proof tetap wajib pada respons 200 yang
/// diterima; retry tidak pernah melonggarkan verifikasi identitas.
fn challenge_health_with<F>(target: &Target, candidates: &[String],
                            mut fetch: F) -> Result<(Value, String), String>
where F: FnMut(&str) -> Option<(u16, String, Option<std::time::Duration>)> {
    let mut last = String::from("proof healthz gagal");
    let mut waited = std::time::Duration::ZERO;
    'candidates: for key in candidates {
        let mut attempt: u32 = 0;
        loop {
            let challenge = random_hex(32); // 64 hex, segar per percobaan
            let (status, body, retry_after) = match fetch(&challenge) {
                Some(v) => v,
                None => { last = "healthz tidak menjawab challenge".into();
                          continue 'candidates; }
            };
            if status == 429 {
                match challenge_429_delay(retry_after, attempt, waited) {
                    Some(delay) => {
                        std::thread::sleep(delay);
                        waited += delay;
                        attempt += 1;
                        continue;
                    }
                    None => {
                        return Err("healthz challenge status 429 (rate limit) \
                                    sesudah retry maks ~3 detik".into());
                    }
                }
            }
            if status != 200 {
                last = format!("healthz challenge status {}", status);
                continue 'candidates;
            }
            let v: Value = match serde_json::from_str(&body) {
                Ok(v) => v,
                Err(_) => { last = "healthz bukan JSON valid".into();
                            continue 'candidates; }
            };
            match verify_health_identity(target, &v, &challenge, key) {
                Ok(()) => return Ok((v, key.clone())),
                Err(e) => { last = e; continue 'candidates; }
            }
        }
    }
    Err(last)
}
/// Challenge server baru; wajib lulus sebelum key dikirim ke stop/update.
/// Mengembalikan (health, key yang terbukti cocok proof). Kandidat DB dan
/// env sama-sama dicoba (challenge segar per kandidat, key tidak pernah
/// dikirim saat challenge); tidak ada yang cocok = Err.
fn challenge_health_proved_in(target: &Target, dir: &str)
    -> Result<(Value, String), String> {
    if target.legacy {
        return Err("server lama tidak mendukung challenge healthz".into());
    }
    let candidates = local_key_candidates_in(dir);
    if candidates.is_empty() {
        return Err("local API key tidak terbaca; proof healthz tidak bisa diverifikasi".into());
    }
    challenge_health_with(target, &candidates, |challenge| {
        http_local_port_full(target.port, "GET",
            &format!("/healthz?challenge={}", challenge), None, None, 3000)
    })
}
fn challenge_health(target: &Target) -> Result<Value, String> {
    challenge_health_in(target, &data_dir())
}
fn challenge_health_in(target: &Target, dir: &str) -> Result<Value, String> {
    challenge_health_proved_in(target, dir).map(|(v, _)| v)
}
fn plain_health(port_num: u16) -> Option<Value> {
    let (status, body) = http_local_port(port_num, "GET", "/healthz", None, None, 1500)?;
    if status != 200 { return None; }
    let v: Value = serde_json::from_str(&body).ok()?;
    if v["ok"].as_bool() != Some(true) { return None; }
    // Versi health polos wajib semver persis, sama seperti di mana pun.
    parse_semver_exact(v["version"].as_str()?)?;
    Some(v)
}

/// Versi dari health polos server legacy; wajib semver persis dan cocok
/// expected bila expected diketahui.
fn legacy_health_version(v: &Value, expected: Option<&str>) -> Result<String, String> {
    if v["ok"].as_bool() != Some(true) { return Err("healthz ok != true".into()); }
    let version = v["version"].as_str()
        .filter(|s| parse_semver_exact(s).is_some())
        .ok_or("healthz legacy version bukan semver persis")?;
    if let Some(want) = expected {
        if version != want {
            return Err(format!("healthz legacy version {} != expected {}", version, want));
        }
    }
    Ok(version.to_string())
}

// ---------- eksekusi tepercaya (doctor/kill/setsid) ----------
fn own_uid() -> Option<u32> {
    // Uid: real effective saved fs — pakai effective.
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            let mut it = rest.split_whitespace();
            let _real = it.next()?;
            return it.next()?.parse().ok();
        }
    }
    None
}
fn trusted_owner_ok(owner_uid: u32, euid: Option<u32>) -> bool {
    owner_uid == 0 || Some(owner_uid) == euid
}
/// Direktori tepercaya: /usr/bin, /bin, dan $PREFIX/bin HANYA bila
/// PREFIX persis prefix Termux asli. PREFIX env sembarangan (di-set
/// penyerang/proses lain ke direktori yang bisa ditulis) diabaikan,
/// supaya kill/setsid/df palsu tidak pernah dieksekusi.
fn trusted_dirs(prefix: Option<&str>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if prefix == Some("/data/data/com.termux/files/usr") {
        dirs.push(PathBuf::from("/data/data/com.termux/files/usr/bin"));
    }
    dirs.push(PathBuf::from("/usr/bin"));
    dirs.push(PathBuf::from("/bin"));
    dirs
}
/// Hanya path tepercaya di atas. Tidak pernah PATH.
/// Kandidat di-canonicalize: symlink hanya diterima bila target canonical
/// tetap di direktori tepercaya yang sama; file canonical wajib reguler,
/// executable, dan owner uid sama dengan euid kita atau root.
fn trusted_bin(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') { return None; }
    let dirs = trusted_dirs(std::env::var("PREFIX").ok().as_deref());
    trusted_bin_in(name, &dirs, own_uid())
}
fn trusted_bin_in(name: &str, dirs: &[PathBuf], euid: Option<u32>) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') { return None; }
    // Direktori tepercaya dalam bentuk canonical (mis. /bin -> /usr/bin).
    let canon_dirs: Vec<PathBuf> = dirs.iter()
        .filter_map(|d| std::fs::canonicalize(d).ok()).collect();
    for d in dirs {
        let cand = d.join(name);
        let Ok(canon) = std::fs::canonicalize(&cand) else { continue };
        // Symlink keluar direktori tepercaya ditolak.
        if canon.parent().map(|par| !canon_dirs.iter().any(|cd| cd == par))
            .unwrap_or(true) { continue; }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            if let Ok(m) = std::fs::metadata(&canon) {
                if m.is_file() && m.permissions().mode() & 0o111 != 0
                    && trusted_owner_ok(m.uid(), euid) {
                    return Some(canon);
                }
            }
        }
        #[cfg(not(unix))]
        if canon.is_file() { return Some(canon); }
    }
    None
}
/// Korban kill grup dari hasil scan /proc (pid, pgrp): hanya anggota
/// grup terbukti, bukan diri sendiri. Scan kosong menghasilkan kosong;
/// pgid tidak pernah ditambahkan mentah sebagai fallback.
fn process_group_victims(pgid: u32, own: u32, scanned: &[(u32, u32)])
    -> Vec<u32> {
    scanned.iter()
        .filter(|(pid, pgrp)| *pgrp == pgid && *pid != own)
        .map(|(pid, _)| *pid)
        .collect()
}
/// Bunuh anggota process group child (pgid = pid child karena
/// process_group(0)) satu per satu lewat kill tepercaya. Sengaja TIDAK
/// memakai `kill -9 -<pgid>`: sebagian kill (toybox/util-linux) dan
/// sandbox menafsirkannya tidak konsisten dan bisa mengenai grup
/// pemanggil. Scan /proc, hanya pid dengan pgrp == pgid, bukan diri
/// sendiri, dan tolak bila pgid ternyata grup kita sendiri.
fn kill_process_group(pgid: u32) {
    if pgid <= 1 { return; }
    let own = std::process::id();
    if pgid == own { return; }
    // Grup kita sendiri: baca pgrp /proc/self/stat (field 5).
    if let Ok(stat) = std::fs::read_to_string("/proc/self/stat") {
        if let Some(rest) = stat.rsplit(") ").next() {
            let f: Vec<&str> = rest.split_whitespace().collect();
            // rest mulai field 3 (state): ppid=f[1], pgrp=f[2].
            if f.get(2).and_then(|v| v.parse::<u32>().ok()) == Some(pgid) {
                return;
            }
        }
    }
    let Some(kill) = trusted_bin("kill") else { return };
    // Scan /proc: hanya pid yang pgrp-nya terbukti == pgid saat ini.
    let mut scanned: Vec<(u32, u32)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(pid) = name.parse::<u32>() else { continue };
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else { continue };
            let Some(rest) = stat.rsplit(") ").next() else { continue };
            let f: Vec<&str> = rest.split_whitespace().collect();
            if let Some(pgrp) = f.get(2).and_then(|v| v.parse::<u32>().ok()) {
                scanned.push((pid, pgrp));
            }
        }
    }
    let victims = process_group_victims(pgid, own, &scanned);
    // Scan kosong = grup sudah mati atau pid sudah dipakai ulang proses
    // lain: JANGAN kill pgid mentah (PID reuse bisa mengenai proses
    // tak bersalah), cukup return. Pemanggil yang memegang Child tetap
    // bisa child.kill() pada handle-nya sendiri.
    if victims.is_empty() { return; }
    for pid in victims {
        if pid == own { continue; }
        if let Ok(mut child) = std::process::Command::new(&kill)
            .args(["-9", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn() {
            let deadline = Instant::now() + std::time::Duration::from_secs(1);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) if Instant::now() >= deadline => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                    Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
                }
            }
        }
    }
}
fn run_timeout(cmd: &Path, args: &[&str], secs: u64) -> Option<std::process::Output> {
    run_timeout_inner(cmd, args, secs, &[], &[], false, None)
}
/// Jalankan dengan timeout keras: child di process group sendiri, stdout
/// dibaca thread ke channel dan join/recv selalu berbatas (cucu proses
/// yang menahan pipe tidak bisa menggantung pemanggil), timeout membunuh
/// anggota process group satu per satu (scan /proc, per-pid) lalu child
/// lewat handle-nya sendiri.
fn run_timeout_inner(cmd: &Path, args: &[&str], secs: u64,
                     env_set: &[(&str, &str)], env_remove: &[&str],
                     clear_env: bool, cwd: Option<&Path>)
    -> Option<std::process::Output> {
    let mut command = std::process::Command::new(cmd);
    command.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if clear_env { command.env_clear(); }
    for (k, v) in env_set { command.env(k, v); }
    for k in env_remove { command.env_remove(k); }
    if let Some(dir) = cwd { command.current_dir(dir); }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command.spawn().ok()?;
    let child_pid = child.id();
    let mut pipe = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < 64 * 1024 {
                        let take = n.min(64 * 1024 - buf.len());
                        buf.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });
    let recv_bounded = |rx: &std::sync::mpsc::Receiver<Vec<u8>>| -> Vec<u8> {
        rx.recv_timeout(std::time::Duration::from_millis(500))
            .unwrap_or_default()
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Pipe bisa ditahan cucu: recv berbatas, lalu bunuh group
                // supaya tidak ada sisa proses/pipe.
                let stdout = match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                    Ok(b) => b,
                    Err(_) => {
                        kill_process_group(child_pid);
                        recv_bounded(&rx)
                    }
                };
                return Some(std::process::Output { status, stdout, stderr: Vec::new() });
            }
            Ok(None) => {
                if start.elapsed().as_secs() >= secs {
                    kill_process_group(child_pid);
                    let _ = child.kill();
                    let deadline = Instant::now() + std::time::Duration::from_secs(2);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) | Err(_) => break,
                            Ok(None) if Instant::now() >= deadline => break,
                            Ok(None) => std::thread::sleep(
                                std::time::Duration::from_millis(20)),
                        }
                    }
                    let _ = recv_bounded(&rx);
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(_) => {
                kill_process_group(child_pid);
                let _ = recv_bounded(&rx);
                return None;
            }
        }
    }
}
/// Validasi file executable: ada, canonical, reguler, bit execute.
/// Mengembalikan path canonical.
fn validate_executable_file(path: &Path) -> Result<PathBuf, String> {
    let canon = canonical_string(path)
        .ok_or_else(|| format!("exe {} tidak ada/tidak bisa di-canonicalize",
                               path.display()))?;
    let m = std::fs::metadata(&canon)
        .map_err(|e| format!("stat exe {}: {}", canon, e))?;
    if !m.is_file() {
        return Err(format!("exe {} bukan file reguler", canon));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if m.permissions().mode() & 0o111 == 0 {
            return Err(format!("exe {} tidak executable", canon));
        }
    }
    Ok(PathBuf::from(canon))
}
/// e_machine ELF (offset 18, u16 sesuai endianness byte 5).
fn elf_machine(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 20 || &bytes[..4] != b"\x7fELF" { return None; }
    match bytes[5] {
        1 => Some(u16::from_le_bytes([bytes[18], bytes[19]])),
        2 => Some(u16::from_be_bytes([bytes[18], bytes[19]])),
        _ => None,
    }
}
fn elf_machine_of_file(path: &Path) -> Option<u16> {
    use std::io::Read as _;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 64];
    let n = f.read(&mut buf).ok()?;
    elf_machine(&buf[..n])
}
/// True bila arsitektur ELF sama dengan host sehingga binary bisa di-probe
/// jalan di sini (Termux arm64: ELF AArch64 di host aarch64).
fn elf_arch_matches_host(machine: Option<u16>) -> bool {
    match (machine, std::env::consts::ARCH) {
        (Some(183), "aarch64") => true,  // EM_AARCH64
        (Some(62), "x86_64") => true,    // EM_X86_64
        (Some(40), "arm") => true,       // EM_ARM
        (Some(243), "riscv64") => true,  // EM_RISCV
        _ => false,
    }
}
/// Validasi ELF binary yang boleh dipasang/dipulihkan (rollback,
/// restore): ukuran wajar binary asli (1..=256 MiB, sama seperti
/// download/dashboard), header utuh (magic, class/data/version,
/// e_type EXEC/DYN, e_ehsize), arsitektur persis host (di Termux
/// AArch64; salah arch ditolak walau diklaim legacy), tabel program
/// header di dalam file, dan setiap segment file-nya tidak
/// melewati akhir file. ELF terpotong (header saja, phdr/segment
/// di luar EOF) dan ELF arch lain tidak pernah lolos hanya karena
/// magic-nya benar atau VERSION.bak/metadata mengklaim legacy.
pub fn validate_executable_elf_bytes(bytes: &[u8]) -> Result<(), String> {
    // Host yang didukung semuanya little-endian; arm 32-bit,
    // sisanya 64-bit.
    let (want_class, want_machine) = match std::env::consts::ARCH {
        "aarch64" => (2u8, 183u16),
        "x86_64" => (2, 62),
        "riscv64" => (2, 243),
        "arm" => (1, 40),
        other => return Err(format!(
            "arsitektur host {} tidak didukung untuk validasi ELF",
            other)),
    };
    validate_elf_bytes_for(bytes, want_class, want_machine)
}
/// Validasi ELF64 LE AArch64 penuh (binary trio/update),
/// terlepas dari arsitektur host yang menjalankan validasi.
pub fn validate_aarch64_elf_bytes(bytes: &[u8]) -> Result<(), String> {
    validate_elf_bytes_for(bytes, 2, 183)
}
fn validate_elf_bytes_for(bytes: &[u8], want_class: u8,
                          want_machine: u16) -> Result<(), String> {
    let len = bytes.len() as u64;
    if !(1024 * 1024..=256 * 1024 * 1024).contains(&len) {
        return Err(format!(
            "ukuran binary tidak wajar ({} byte, wajib 1..=256 MiB)", len));
    }
    if &bytes[..4] != b"\x7fELF" {
        return Err("bukan binary ELF (magic salah)".into());
    }
    let (ehsize, phentsize) = if want_class == 2 {
        (64u16, 56u16)
    } else {
        (52u16, 32u16)
    };
    if bytes[4] != want_class || bytes[5] != 1 || bytes[6] != 1 {
        return Err(format!(
            "header ELF tidak cocok host (class {}, data {}, version {}; \
             wajib class {}, little-endian, version 1)",
            bytes[4], bytes[5], bytes[6], want_class));
    }
    let u16le = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
    let u32le = |at: usize| u32::from_le_bytes(
        [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let e_type = u16le(16);
    let e_machine = u16le(18);
    if !matches!(e_type, 2 | 3) || u32le(20) != 1 {
        return Err(format!(
            "header ELF bukan executable (e_type {}, e_version {})",
            e_type, u32le(20)));
    }
    if e_machine != want_machine {
        return Err(format!(
            "arsitektur ELF salah (e_machine {}, host {} wajib {})",
            e_machine, std::env::consts::ARCH, want_machine));
    }
    let is64 = want_class == 2;
    let e_entry = if is64 {
        u64::from_le_bytes(bytes[24..32].try_into().unwrap())
    } else {
        u32le(24) as u64
    };
    if e_entry == 0 {
        return Err("header ELF tanpa entry point (e_entry 0)".into());
    }
    let (e_phoff, e_shoff, e_ehsize, e_phentsize, e_phnum,
         e_shentsize, e_shnum) = if is64 {
        let u64le = |at: usize| u64::from_le_bytes(
            bytes[at..at + 8].try_into().unwrap());
        (u64le(32), u64le(40), u16le(52), u16le(54), u16le(56),
         u16le(58), u16le(60))
    } else {
        (u32le(28) as u64, u32le(32) as u64, u16le(40), u16le(42),
         u16le(44), u16le(46), u16le(48))
    };
    if e_ehsize != ehsize || e_phentsize != phentsize
        || e_phnum == 0 || e_phnum == 0xffff {
        return Err(format!(
            "header ELF terpotong/tidak wajar (e_ehsize {}, \
             e_phentsize {}, e_phnum {})",
            e_ehsize, e_phentsize, e_phnum));
    }
    let ph_table_end = e_phoff
        .checked_add(e_phnum as u64 * e_phentsize as u64)
        .filter(|end| e_phoff >= ehsize as u64 && *end <= len)
        .ok_or_else(|| format!(
            "tabel program header ELF di luar file (phoff {}, phnum {}, \
             ukuran {}): binary terpotong", e_phoff, e_phnum, len))?;
    let _ = ph_table_end;
    // Setiap segment: rentang file-nya wajib di dalam file ini.
    // Wajib ada PT_LOAD executable (PF_X) yang memuat e_entry di
    // rentang file-backed-nya: ELF tanpa PT_LOAD, PT_LOAD tidak
    // executable, atau entry di luar segment executable bukan
    // binary yang bisa jalan walau header/segment lain utuh.
    let mut has_pt_load = false;
    let mut entry_in_exec_load = false;
    for i in 0..e_phnum as u64 {
        let at = (e_phoff + i * e_phentsize as u64) as usize;
        let (p_type, p_flags, p_offset, p_vaddr, p_filesz, p_memsz,
             p_align) = if is64 {
            let u64le = |o: usize| u64::from_le_bytes(
                bytes[at + o..at + o + 8].try_into().unwrap());
            (u32le(at), u32le(at + 4), u64le(8), u64le(16),
             u64le(32), u64le(40), u64le(48))
        } else {
            (u32le(at), u32le(at + 24), u32le(at + 4) as u64,
             u32le(at + 8) as u64, u32le(at + 16) as u64,
             u32le(at + 20) as u64, u32le(at + 28) as u64)
        };
        if p_filesz > 0
            && p_offset.checked_add(p_filesz)
                .map(|end| end > len).unwrap_or(true) {
            return Err(format!(
                "segment ELF {} melewati akhir file (offset {}, \
                 filesz {}, ukuran {}): binary terpotong",
                i, p_offset, p_filesz, len));
        }
        if p_type == 1 {
            has_pt_load = true;
            // PT_LOAD: memsz tidak boleh lebih kecil dari filesz,
            // rentang virtual tidak overflow, align pangkat dua
            // dan kongruen offset/vaddr.
            if p_memsz < p_filesz {
                return Err(format!(
                    "segment PT_LOAD ELF {} tidak wajar (memsz {} < filesz {})",
                    i, p_memsz, p_filesz));
            }
            if p_vaddr.checked_add(p_memsz).is_none() {
                return Err(format!(
                    "segment PT_LOAD ELF {} overflow rentang virtual", i));
            }
            if p_align > 1
                && (!p_align.is_power_of_two()
                    || p_vaddr % p_align != p_offset % p_align) {
                return Err(format!(
                    "segment PT_LOAD ELF {} align tidak wajar ({})",
                    i, p_align));
            }
            if p_flags & 1 != 0 && p_filesz > 0
                && e_entry >= p_vaddr
                && p_vaddr.checked_add(p_filesz)
                    .map(|end| e_entry < end).unwrap_or(false) {
                entry_in_exec_load = true;
            }
        }
    }
    if !has_pt_load {
        return Err("ELF tanpa segment PT_LOAD, bukan executable".into());
    }
    if !entry_in_exec_load {
        return Err(format!(
            "entry point ELF {:#x} tidak di dalam PT_LOAD executable",
            e_entry));
    }
    // Tabel section header bila ada wajib di dalam file juga.
    if e_shoff > 0 {
        let want_shentsize = if is64 { 64 } else { 40 };
        if e_shentsize != want_shentsize {
            return Err(format!(
                "header ELF tidak wajar (e_shentsize {})", e_shentsize));
        }
        let table = if e_shnum > 0 {
            e_shnum as u64 * e_shentsize as u64
        } else {
            e_shentsize as u64
        };
        if e_shoff.checked_add(table).map(|end| end > len).unwrap_or(true) {
            return Err(format!(
                "tabel section header ELF di luar file (shoff {}, \
                 ukuran {}): binary terpotong", e_shoff, len));
        }
    }
    Ok(())
}
/// Validasi ELF file reguler (symlink ditolak) untuk rollback:
/// header/ukuran/arch/segment seperti validate_executable_elf_bytes.
pub fn validate_executable_elf_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("stat {}: {}", path.display(), e))?;
    if !meta.is_file() {
        return Err(format!(
            "{} bukan file reguler (symlink ditolak)", path.display()));
    }
    if !(1024 * 1024..=256 * 1024 * 1024).contains(&meta.len()) {
        return Err(format!(
            "{} ukuran binary tidak wajar ({} byte, wajib 1..=256 MiB)",
            path.display(), meta.len()));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("baca {}: {}", path.display(), e))?;
    if bytes.len() as u64 != meta.len() {
        return Err(format!("{} berubah saat dibaca", path.display()));
    }
    validate_executable_elf_bytes(&bytes)
        .map_err(|e| format!("{}: {}", path.display(), e))
}
/// Buat direktori temp probe unik mode 700 di samping binary yang
/// di-probe (direktori exe memang harus bisa ditulis jalur update),
/// berisi subdir data/ dan home/. Nama acak + create_dir eksklusif:
/// tidak mengikuti symlink yang sudah ada.
fn make_probe_temp(path: &Path) -> Result<PathBuf, String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for _ in 0..16 {
        let root = parent.join(format!(
            ".nekorouter-probe.{}.{}", std::process::id(), random_hex(8)));
        match std::fs::create_dir(&root) {
            Ok(()) => {
                let setup = (|| -> Result<PathBuf, String> {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(&root,
                            std::fs::Permissions::from_mode(0o700))
                            .map_err(|e| e.to_string())?;
                    }
                    for sub in ["data", "home"] {
                        std::fs::create_dir(root.join(sub))
                            .map_err(|e| e.to_string())?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ = std::fs::set_permissions(root.join(sub),
                                std::fs::Permissions::from_mode(0o700));
                        }
                    }
                    std::fs::canonicalize(&root)
                        .map_err(|e| format!("canonicalize {}: {}", root.display(), e))
                })();
                match setup {
                    Ok(canon) => return Ok(canon),
                    Err(e) => {
                        let _ = std::fs::remove_dir_all(&root);
                        return Err(format!("buat temp probe di {}: {}",
                                           parent.display(), e));
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!(
                "buat temp probe di {}: {}", parent.display(), e)),
        }
    }
    Err(format!("tidak bisa membuat temp probe unik di {}", parent.display()))
}
/// Port loopback bebas sesaat, tidak sama port asli instance.
fn free_probe_port(real_port: u16) -> Result<u16, String> {
    for _ in 0..16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .map_err(|e| format!("cari port bebas probe: {}", e))?;
        let p = listener.local_addr()
            .map_err(|e| format!("port bebas probe: {}", e))?.port();
        drop(listener);
        if p != real_port && p != 0 { return Ok(p); }
    }
    Err("tidak dapat port bebas untuk probe".into())
}
/// Probe `<binary> version` timeout 5 detik, arsitektur sama host saja.
/// SELALU terisolasi penuh, tanpa kecuali: env_clear (key/env asli tidak
/// pernah diwarisi), DATA_DIR dan HOME temp unik, PORT bebas (bukan port
/// asli), cwd di temp, timeout membunuh process group per-pid. Jadi
/// binary legacy yang menafsirkan argumen tak dikenal sebagai serve
/// hanya bisa serve di temp dengan port bebas lalu dibunuh timeout:
/// gagal bersih tanpa menyentuh DATA_DIR/PORT/key asli, walau
/// VERSION.bak/expected mengklaim >= 0.9 padahal isi binary legacy.
/// Output wajib persis "vX.Y.Z" semver persis.
/// Ok(None) = probe dilewati (arch beda host).
fn probe_binary_version(path: &Path, _real_dir: &str, real_port: u16)
    -> Result<Option<String>, String> {
    // Bukan ELF sama sekali = binary rusak, bukan "arch beda host":
    // probe gagal, metadata/VERSION tidak dipercaya membabi buta.
    // ELF arch lain yang sah saja yang dilewati (Ok(None)).
    let machine = elf_machine_of_file(path).ok_or_else(|| format!(
        "probe version {} bukan binary ELF", path.display()))?;
    if !elf_arch_matches_host(Some(machine)) {
        return Ok(None);
    }
    // Path absolut wajib: cwd child dipindah ke temp probe.
    let exe = PathBuf::from(canonical_string(path)
        .ok_or_else(|| format!("probe {} tidak bisa di-canonicalize",
                               path.display()))?);
    let root = make_probe_temp(&exe)?;
    let result = (|| -> Result<Option<String>, String> {
        let data = root.join("data");
        let home = root.join("home");
        let probe_port = free_probe_port(real_port)?;
        let data_s = data.to_string_lossy().into_owned();
        let home_s = home.to_string_lossy().into_owned();
        let port_s = probe_port.to_string();
        let out = run_timeout_inner(&exe, &["version"], 5,
            &[("DATA_DIR", &data_s), ("HOME", &home_s),
              ("TMPDIR", &home_s), ("PORT", &port_s)],
            &[], true, Some(&home))
            .ok_or_else(|| format!(
                "probe version {} timeout/gagal jalan (binary lama yang \
                 serve di temp terisolasi juga berakhir di sini)",
                path.display()))?;
        if !out.status.success() {
            return Err(format!("probe version {} keluar {}",
                               path.display(), out.status));
        }
        let text = String::from_utf8(out.stdout)
            .map_err(|_| format!("probe version {} output bukan UTF-8",
                                  path.display()))?;
        let v = text.strip_suffix('\n').unwrap_or(&text);
        let v = v.strip_suffix('\r').unwrap_or(v);
        let version = v.strip_prefix('v')
            .filter(|s| parse_semver_exact(s).is_some())
            .ok_or_else(|| format!(
                "probe version {} output bukan vX.Y.Z persis: {:?}",
                path.display(), clean(v)))?;
        Ok(Some(version.to_string()))
    })();
    // Temp selalu dibersihkan, termasuk sesudah legacy serve dibunuh.
    let _ = std::fs::remove_dir_all(&root);
    result
}
/// Probe dan wajib cocok expected bila probe berjalan di host ini.
fn probe_binary_version_expected(path: &Path, expected: &str, dir: &str,
                                 port_num: u16) -> Result<(), String> {
    match probe_binary_version(path, dir, port_num)? {
        Some(v) if v != expected => Err(format!(
            "binary {} versi {} != expected {}; tidak dipakai",
            path.display(), v, expected)),
        _ => Ok(()),
    }
}
/// Verifikasi klaim versi file (VERSION/VERSION.bak/metadata)
/// terhadap isi binary: probe aman terisolasi, hasil probe menang
/// atas klaim yang basi/berbohong (termasuk klaim legacy padahal
/// binary >=0.9 menjawab version). ELF wajib utuh dan arch host
/// (validate_executable_elf_file) sebelum klaim apa pun dipakai.
/// Probe gagal hanya ditoleransi untuk klaim legacy (binary legacy
/// memang tidak menjawab version); klaim >=0.9 gagal probe = Err.
fn probe_claimed_version(path: &Path, claim: &str, dir: &str,
                         port_num: u16) -> Result<String, String> {
    // ELF terpotong/salah arch/ukuran tidak wajar ditolak walau
    // klaimnya legacy: file teks/rusak/arch lain bukan binary lama
    // yang bisa di-rollback di host ini.
    validate_executable_elf_file(path).map_err(|e| format!(
        "{} bukan binary ELF utuh host ini ({}); klaim versi v{} ditolak",
        path.display(), e, claim))?;
    match probe_binary_version(path, dir, port_num) {
        Ok(Some(probed)) => Ok(probed),
        Ok(None) => Ok(claim.to_string()),
        Err(_e) if is_legacy_version(claim) => Ok(claim.to_string()),
        Err(e) => Err(format!(
            "klaim versi v{} untuk {} tapi probe gagal ({}); \
             versi tidak bisa dibuktikan",
            claim, path.display(), e)),
    }
}
fn run_trusted(name: &str, args: &[&str], secs: u64) -> Option<std::process::Output> {
    run_timeout(&trusted_bin(name)?, args, secs)
}
/// kill hanya lewat binary tepercaya, dengan timeout status.
fn kill_pid(pid: u32, sig: &str) -> bool {
    if sig != "TERM" && sig != "KILL" { return false; }
    match run_trusted("kill", &[&format!("-{}", sig), &pid.to_string()], 3) {
        Some(out) => out.status.success(),
        None => false,
    }
}
/// Bunuh hanya proses yang identitas pid+start_time masih cocok persis.
/// Dipakai untuk server baru lahir yang gagal verifikasi, bukan server
/// lama milik user (itu hanya SIGTERM lewat stop terverifikasi).
fn kill_identified(pid: u32, start_time: &str) {
    let alive_same = |pid: u32| match proc_info(pid) {
        Some((state, start)) => state != 'Z' && state != 'X' && start == start_time,
        None => false,
    };
    if !alive_same(pid) { return; }
    let _ = kill_pid(pid, "TERM");
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while Instant::now() < deadline {
        if !alive_same(pid) { return; }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    if alive_same(pid) {
        let _ = kill_pid(pid, "KILL");
        let deadline = Instant::now() + std::time::Duration::from_secs(3);
        while Instant::now() < deadline && alive_same(pid) {
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
    }
}
fn wait_gone(pid: u32, start_time: &str, port_num: u16, secs: u64) -> bool {
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        let gone = match proc_info(pid) {
            None => true,
            Some((state, start)) => state == 'Z' || state == 'X' || start != start_time,
        };
        if gone && !port_has_listener(port_num) { return true; }
        if Instant::now() >= deadline { return false; }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

// ---------- status / stop ----------
fn status_cmd() -> i32 {
    match target_state() {
        Ok(TargetState::Running(t)) => {
            if t.legacy {
                match plain_health(t.port) {
                    Some(h) => {
                        println!("{} jalan (server lama v{}, identitas socket/exe/argv terverifikasi)",
                                 ok("NekoRouter"), clean(h["version"].as_str().unwrap_or("?")));
                    }
                    None => {
                        println!("{} proses pid {} terverifikasi tapi /healthz tidak menjawab.",
                                 warn("NekoRouter"), t.pid);
                        return 1;
                    }
                }
            } else {
                match challenge_health(&t) {
                    Ok(_) => println!("{} jalan (identitas healthz terverifikasi proof)",
                                      ok("NekoRouter")),
                    Err(e) => {
                        // Jelas: prosesnya ada, tapi identitasnya TIDAK
                        // terverifikasi. Bukan "tidak jalan", bukan pula
                        // sehat; key tidak pernah dikirim pada jalur ini.
                        eprintln!("{} proses pid {} v{} ada dan terverifikasi socket/exe/argv,                                    tapi proof healthz GAGAL: {}",
                                  bad("NekoRouter"), t.pid,
                                  clean(t.version.as_deref().unwrap_or("?")), clean(&e));
                        eprintln!("Status: TIDAK terverifikasi. Penyebab umum: ROUTER_API_KEY                                    atau DATA_DIR sesi ini beda dari server yang jalan, atau                                    key lokal di database sudah diganti. Samakan env-nya lalu                                    coba lagi; key tidak dikirim selama proof gagal.");
                        println!("{}v{}", label("Versi"), clean(t.version.as_deref().unwrap_or("?")));
                        println!("{}http://127.0.0.1:{}/dashboard", label("Dashboard"), t.port);
                        println!("{}{}", label("PID"), t.pid);
                        return 1;
                    }
                }
                println!("{}v{}", label("Versi"), clean(t.version.as_deref().unwrap_or("?")));
            }
            println!("{}http://127.0.0.1:{}/v1", label("Base URL"), t.port);
            println!("{}http://127.0.0.1:{}/dashboard", label("Dashboard"), t.port);
            println!("{}{}", label("PID"), t.pid);
            println!("{}{}", label("Data"), clean(&db_path().display().to_string()));
            0
        }
        Ok(TargetState::NoServer { .. }) => {
            println!("{} tidak jalan di port {}.", warn("NekoRouter"), port());
            println!("Jalankan: termux-wake-lock && ./nekorouter");
            1
        }
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); 1 }
    }
}
/// Stop dengan operation lock sudah dipegang pemanggil.
/// Ok(false) = memang tidak jalan (pidfile stale dibersihkan).
fn stop_locked(dir: &str, port_num: u16, lock_token: Option<&str>) -> Result<bool, String> {
    let target = match target_state_in(dir, port_num)? {
        TargetState::NoServer { stale } => {
            if let Some(s) = &stale { remove_stale_pidfile(dir, s); }
            return Ok(false);
        }
        TargetState::Running(t) => t,
    };
    if !target.legacy {
        // Proof dulu dengan kandidat key DB+env; key hanya dikirim sesudah
        // proof cocok salah satu kandidat.
        match challenge_health_proved_in(&target, dir) {
            Ok((_, proved_key)) => {
                // Revalidasi sesaat sebelum mengirim key (anti TOCTOU).
                match target_state_in(dir, port_num)? {
                    TargetState::Running(t2) if t2.pid == target.pid
                        && t2.start_time == target.start_time => {}
                    _ => return Err("identitas server berubah sebelum stop; dibatalkan, key tidak dikirim".into()),
                }
                if let Some((200, _)) = http_local_port(port_num, "POST",
                        "/api/server/stop", Some(&proved_key), lock_token, 5000) {
                    if wait_gone(target.pid, &target.start_time, port_num, 15) {
                        remove_pidfile_if_target(dir, &target);
                        return Ok(true);
                    }
                    return Err("server menerima stop tapi tidak berhenti dalam 15 detik".into());
                }
                // Endpoint gagal: jatuh ke SIGTERM terverifikasi di bawah.
            }
            Err(e) => {
                // Proof gagal (mis. key env server beda dari DB/env CLI)
                // tapi identitas proses/socket/exe/argv/start sudah
                // terbukti target_state: jangan terkunci, fallback SIGTERM
                // TANPA mengirim key apa pun.
                eprintln!("{} proof healthz gagal ({}); identitas proses terverifikasi, \
                           fallback SIGTERM tanpa mengirim key.",
                          warn("PERINGATAN:"), clean(&e));
            }
        }
    }
    // Server lama: SIGTERM saja, tanpa key. Server baru fallback sama.
    match target_state_in(dir, port_num)? {
        TargetState::Running(t2) if t2.pid == target.pid
            && t2.start_time == target.start_time => {}
        TargetState::NoServer { .. } => {
            if wait_gone(target.pid, &target.start_time, port_num, 5) {
                remove_pidfile_if_target(dir, &target);
                return Ok(true);
            }
            return Err("identitas server berubah sebelum SIGTERM; dibatalkan".into());
        }
        _ => return Err("identitas server berubah sebelum SIGTERM; dibatalkan".into()),
    }
    if !kill_pid(target.pid, "TERM") {
        return Err("tidak bisa mengirim SIGTERM lewat kill tepercaya. \
                    Stop manual: Ctrl+C di sesi server.".into());
    }
    if wait_gone(target.pid, &target.start_time, port_num, 15) {
        remove_pidfile_if_target(dir, &target);
        Ok(true)
    } else {
        Err("server tidak berhenti dalam 15 detik sesudah SIGTERM. \
             Stop manual: Ctrl+C di sesi server.".into())
    }
}
fn stop_cmd() -> i32 {
    let lock = match acquire_operation_lock("stop") {
        Ok(l) => l,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    match stop_locked(&data_dir(), port(), Some(lock.token())) {
        Ok(true) => { println!("{} server berhenti.", ok("OK")); 0 }
        Ok(false) => { println!("{} server tidak jalan.", warn("INFO")); 0 }
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); 1 }
    }
}

// ---------- start background terverifikasi ----------
fn open_server_log(dir: &str) -> Result<std::fs::File, String> {
    let dirp = Path::new(dir);
    std::fs::create_dir_all(dirp).map_err(|e| format!("buat DATA_DIR {}: {}", dir, e))?;
    let path = dirp.join("server.log");
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.is_file() {
            return Err(format!("{} bukan file reguler (symlink ditolak)", path.display()));
        }
        // Rotasi di atas 5 MB, simpan satu generasi, permission 600.
        if meta.len() > 5 * 1024 * 1024 {
            let rotated = dirp.join("server.log.1");
            if std::fs::rename(&path, &rotated).is_ok() {
                #[cfg(unix)]
                { use std::os::unix::fs::PermissionsExt;
                  let _ = std::fs::set_permissions(&rotated,
                      std::fs::Permissions::from_mode(0o600)); }
                fsync_dir(dirp);
            }
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(O_NOFOLLOW);
    }
    let f = opts.open(&path).map_err(|e| format!("buka {}: {}", path.display(), e))?;
    #[cfg(unix)]
    { use std::os::unix::fs::PermissionsExt;
      let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600)); }
    fsync_dir(dirp);
    Ok(f)
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum StartMode { Auto, New, Legacy }
fn start_mode_for_expected(expected_version: Option<&str>) -> StartMode {
    match expected_version {
        Some(v) if is_legacy_version(v) => StartMode::Legacy,
        Some(_) => StartMode::New,
        None => StartMode::Auto,
    }
}
/// Start background dan verifikasi stabil 3 detik. Mode dari
/// expected_version: >= 0.9 = pidfile JSON + challenge proof; < 0.9 =
/// legacy (pidfile "pid port", socket/exe/argv terverifikasi, health
/// polos version cocok); None = auto terima salah satu yang terbukti.
/// Server sehat yang sudah jalan tidak pernah dibunuh: cek awal menolak.
pub fn start_background_verified(exe: &Path, expected_version: Option<&str>)
    -> Result<u32, String> {
    start_background_verified_in(exe, expected_version, &data_dir(), port())
}
fn start_background_verified_in(exe: &Path, expected_version: Option<&str>,
                                dir: &str, port_num: u16) -> Result<u32, String> {
    start_background_verified_mode_in(
        exe, expected_version, start_mode_for_expected(expected_version),
        dir, port_num)
}
fn start_background_verified_mode_in(exe: &Path, expected_version: Option<&str>,
                                     mode: StartMode, dir: &str, port_num: u16)
    -> Result<u32, String> {
    if let Some(v) = expected_version {
        if parse_semver_exact(v).is_none() {
            return Err(format!("expected_version tidak valid: {:?}", v));
        }
    }
    let exe_canon = validate_executable_file(exe)?
        .to_string_lossy().into_owned();
    // Tidak boleh ada server/pendengar lain; pidfile stale boleh ditimpa.
    // Server legacy sehat yang sudah jalan ditolak di sini tanpa dibunuh.
    let stale = match target_state_in(dir, port_num)? {
        TargetState::Running(t) => {
            return Err(format!("server sudah jalan (pid {} v{}); tidak disentuh",
                               t.pid, t.version.as_deref().unwrap_or("lama")));
        }
        TargetState::NoServer { stale } => stale,
    };
    let data_canonical = {
        std::fs::create_dir_all(dir).map_err(|e| format!("buat DATA_DIR {}: {}", dir, e))?;
        canonical_data_dir_in(dir)?
    };
    let log = open_server_log(dir)?;
    let log2 = log.try_clone().map_err(|e| e.to_string())?;
    // Spawn tanpa ambiguitas fork: setsid --wait (wrapper tetap hidup,
    // identitas server dari pidfile+verifikasi), else nohup (exec, pid
    // sama), else langsung. setsid tanpa --wait tidak dipakai.
    let mut cmd = if let Some(setsid) = trusted_bin("setsid").filter(|p| {
        run_timeout(p, &["--help"], 3)
            .map(|o| String::from_utf8_lossy(&o.stdout).contains("--wait"))
            .unwrap_or(false)
    }) {
        let mut c = std::process::Command::new(setsid);
        c.arg("--wait").arg(&exe_canon).arg("serve");
        c
    } else if let Some(nohup) = trusted_bin("nohup") {
        let mut c = std::process::Command::new(nohup);
        c.arg(&exe_canon).arg("serve");
        c
    } else {
        let mut c = std::process::Command::new(&exe_canon);
        c.arg("serve");
        c
    };
    let mut child = cmd.envs(std::env::vars())
        .env("DATA_DIR", dir)
        .env("PORT", port_num.to_string())
        .env_remove("UPDATE_RESTART")
        .stdin(std::process::Stdio::null())
        .stdout(log).stderr(log2)
        .spawn().map_err(|e| format!("jalankan {}: {}", exe_canon, e))?;
    let child_pid = child.id();
    let child_start = proc_info(child_pid).map(|(_, s)| s).unwrap_or_default();
    // Identitas server spawn kita yang teramati dari pidfile cocok spawn.
    let mut spawned: Option<(u32, String)> = None;

    let deadline = Instant::now() + std::time::Duration::from_secs(25);
    // pid,start,version,legacy,sejak
    let mut verified: Option<(u32, String, String, bool, Instant)> = None;
    let mut last_err = String::from("healthz belum menjawab");
    macro_rules! fail {
        ($msg:expr) => {{
            // Cleanup: bunuh server spawn kita yang teridentifikasi dan
            // wrapper/child kita. Proses/server lain tidak disentuh.
            if let Some((pid, start)) = &spawned {
                if *pid != child_pid { kill_identified(*pid, start); }
            }
            if !child_start.is_empty() { kill_identified(child_pid, &child_start); }
            let _ = child.kill();
            let _ = child.wait();
            return Err($msg);
        }};
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                fail!(format!(
                    "server langsung keluar ({}) sebelum terverifikasi. Lihat log: {}",
                    status, Path::new(dir).join("server.log").display()));
            }
            Ok(None) => {}
            Err(e) => { fail!(format!("cek child: {}", e)); }
        }
        match read_pidfile_at(dir) {
            Ok(Some(pf)) => {
                // Pidfile stale persis yang ada sebelum spawn: tunggu ditimpa.
                let is_stale = stale.as_ref().map(|st| {
                    st.pid == pf.pid && st.port == pf.port
                        && st.start_time == pf.start_time && st.legacy == pf.legacy
                        && spawned.is_none()
                }).unwrap_or(false);
                if is_stale {
                    // lanjut menunggu
                } else if !pf.legacy && pf.port == port_num
                    && pf.exe.as_deref() == Some(exe_canon.as_str())
                    && pf.data_dir.as_deref() == Some(data_canonical.as_str()) {
                    // --- format baru ---
                    if mode == StartMode::Legacy {
                        if let Some(start) = &pf.start_time {
                            spawned = Some((pf.pid, start.clone()));
                        }
                        fail!("server baru lahir format pidfile baru padahal mode legacy; dibunuh".into());
                    }
                    if let Some(start) = &pf.start_time {
                        spawned = Some((pf.pid, start.clone()));
                    }
                    if let Some(want) = expected_version {
                        if pf.version.as_deref() != Some(want) {
                            let got = pf.version.clone().unwrap_or_else(|| "?".into());
                            fail!(format!(
                                "server baru lahir versi {} != expected {}; dibunuh, tidak diterima",
                                got, want));
                        }
                    }
                    match target_state_in(dir, port_num) {
                        Ok(TargetState::Running(t)) if !t.legacy && t.pid == pf.pid
                            && Some(t.start_time.as_str()) == pf.start_time.as_deref() => {
                            match challenge_health_in(&t, dir) {
                                Ok(_) => {
                                    let version = t.version.clone().unwrap_or_default();
                                    match &verified {
                                        None => verified = Some((
                                            t.pid, t.start_time.clone(), version,
                                            false, Instant::now())),
                                        Some((pid, start, ver, legacy, since)) => {
                                            if *pid != t.pid || *start != t.start_time
                                                || *ver != version || *legacy {
                                                fail!("identitas server berubah selama verifikasi 3 detik; dibunuh".into());
                                            }
                                            if since.elapsed()
                                                >= std::time::Duration::from_secs(3) {
                                                return Ok(t.pid);
                                            }
                                        }
                                    }
                                }
                                Err(e) => {
                                    if verified.is_some() {
                                        fail!(format!(
                                            "proof healthz gagal selama verifikasi 3 detik: {}; dibunuh", e));
                                    }
                                    last_err = e;
                                }
                            }
                        }
                        Ok(_) => { last_err = "pidfile belum cocok target terverifikasi".into(); }
                        Err(e) => {
                            if verified.is_some() {
                                fail!(format!(
                                    "identitas gagal selama verifikasi 3 detik: {}; dibunuh", e));
                            }
                            last_err = e;
                        }
                    }
                } else if pf.legacy && pf.port == port_num {
                    // --- format legacy ---
                    // Pastikan proses pidfile benar spawn kita: exe /proc
                    // sama persis exe spawn + argv server persis. Bila bukan,
                    // itu server lain: jangan bunuh dia, batalkan spawn kita.
                    let proc_exe = proc_exe_string(pf.pid);
                    let argv_ok = proc_argv(pf.pid)
                        .map(|a| argv_shape_ok(&a)
                            && argv0_matches(&a[0], &exe_canon, pf.pid))
                        .unwrap_or(false);
                    if proc_exe.as_deref() != Some(exe_canon.as_str()) || !argv_ok {
                        // Mungkin pidfile stale pid reuse / server asing.
                        if verified.is_some() {
                            fail!("identitas legacy berubah selama verifikasi 3 detik; spawn dibunuh".into());
                        }
                        last_err = format!(
                            "pidfile legacy pid {} exe/argv bukan spawn ini", pf.pid);
                        // Bila proses itu hidup dan memegang port, target_state
                        // di bawah akan menolak; jangan terima health-nya.
                        match target_state_in(dir, port_num) {
                            Ok(TargetState::Running(t)) if t.pid == pf.pid => {
                                fail!("pidfile server legacy lain muncul saat start; spawn dibatalkan, server lain tidak disentuh".into());
                            }
                            _ => {}
                        }
                    } else {
                        if mode == StartMode::New {
                            if let Some((_, start)) = proc_info(pf.pid) {
                                spawned = Some((pf.pid, start));
                            }
                            fail!("server baru lahir format legacy padahal mode baru; dibunuh".into());
                        }
                        if let Some((_, start)) = proc_info(pf.pid) {
                            spawned = Some((pf.pid, start));
                        }
                        match target_state_in(dir, port_num) {
                            Ok(TargetState::Running(t)) if t.legacy
                                && t.pid == pf.pid && t.exe == exe_canon => {
                                match plain_health(port_num)
                                    .ok_or_else(|| "healthz legacy tidak menjawab".to_string())
                                    .and_then(|h| legacy_health_version(
                                        &h, expected_version)) {
                                    Ok(version) => match &verified {
                                        None => verified = Some((
                                            t.pid, t.start_time.clone(), version,
                                            true, Instant::now())),
                                        Some((pid, start, ver, legacy, since)) => {
                                            if *pid != t.pid || *start != t.start_time
                                                || *ver != version || !*legacy {
                                                fail!("identitas legacy berubah selama verifikasi 3 detik; dibunuh".into());
                                            }
                                            if since.elapsed()
                                                >= std::time::Duration::from_secs(3) {
                                                return Ok(t.pid);
                                            }
                                        }
                                    },
                                    Err(e) => {
                                        if verified.is_some() {
                                            fail!(format!(
                                                "health legacy gagal selama verifikasi 3 detik: {}; dibunuh", e));
                                        }
                                        // Versi health beda expected pada server
                                        // spawn kita sendiri = binary salah:
                                        // gagal cepat, jangan tunggu timeout.
                                        if expected_version.is_some()
                                            && e.contains("!= expected") {
                                            fail!(format!("{}; spawn dibunuh", e));
                                        }
                                        last_err = e;
                                    }
                                }
                            }
                            Ok(_) => { last_err = "target legacy belum terverifikasi socket".into(); }
                            Err(e) => {
                                if verified.is_some() {
                                    fail!(format!(
                                        "identitas legacy gagal selama verifikasi 3 detik: {}; dibunuh", e));
                                }
                                last_err = e;
                            }
                        }
                    }
                } else if pf.port == port_num {
                    // Pidfile server lain (exe/data beda) muncul: jangan bunuh
                    // dia, bunuh spawn kita, jangan terima health-nya.
                    fail!("pidfile server lain muncul saat start; spawn dibatalkan, server lain tidak disentuh".into());
                }
            }
            Ok(None) => {}
            Err(e) => { last_err = e; }
        }
        if Instant::now() >= deadline {
            fail!(format!(
                "server tidak terverifikasi dalam 25 detik ({}). Lihat log: {}",
                clean(&last_err), Path::new(dir).join("server.log").display()));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}
fn restart_cmd() -> i32 {
    let lock = match acquire_operation_lock("restart") {
        Ok(l) => l,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Exe dari server berjalan (bukan current_exe salinan lama); bila tidak
    // ada server, current_exe. Mode/expected dari server berjalan supaya
    // binary legacy di-restart sebagai legacy, bukan dipaksa challenge.
    let (exe, expected, mode) = match target_state() {
        Ok(TargetState::Running(t)) => {
            if t.legacy {
                let version = plain_health(t.port)
                    .and_then(|h| legacy_health_version(&h, None).ok());
                (PathBuf::from(t.exe), version, StartMode::Legacy)
            } else {
                (PathBuf::from(t.exe), t.version.clone(), StartMode::New)
            }
        }
        Ok(TargetState::NoServer { .. }) => match std::env::current_exe() {
            Ok(e) => (e, None, StartMode::Auto),
            Err(e) => { eprintln!("{} {}", bad("GAGAL:"), e); return 1; }
        },
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Exe wajib ada/canonical/executable SEBELUM stop: restart tidak boleh
    // mematikan server sehat lalu baru tahu exe hilang.
    let exe = match validate_executable_file(&exe) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{} {} Restart dibatalkan, server tidak disentuh.",
                      bad("GAGAL:"), clean(&e));
            return 1;
        }
    };
    if let Err(e) = stop_locked(&data_dir(), port(), Some(lock.token())) {
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    let start = |exe: &Path| start_background_verified_mode_in(
        exe, expected.as_deref(), mode, &data_dir(), port());
    match start(&exe) {
        Ok(pid) => {
            println!("{} jalan lagi (PID {}).", ok("NekoRouter"), pid);
            println!("{}http://127.0.0.1:{}/dashboard", label("Dashboard"), port());
            println!("{}{}", label("Log file"), clean(&log_path().display().to_string()));
            0
        }
        Err(e) => {
            eprintln!("{} start gagal: {}. Mencoba pulihkan exe yang sama...",
                      warn("PERINGATAN:"), clean(&e));
            std::thread::sleep(std::time::Duration::from_secs(1));
            match start(&exe) {
                Ok(pid) => {
                    println!("{} pulih dan jalan lagi (PID {}).", ok("NekoRouter"), pid);
                    0
                }
                Err(e2) => {
                    eprintln!("{} restart gagal dan pemulihan gagal: {}",
                              bad("GAGAL:"), clean(&e2));
                    1
                }
            }
        }
    }
}

// ---------- log ----------
fn parse_log_args(args: &[String]) -> Result<(i64, bool), String> {
    let parse_n = |s: &str| -> Result<i64, String> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit())
            || (s.len() > 1 && s.starts_with('0')) {
            return Err(format!("jumlah log tidak valid: {:?}", s));
        }
        match s.parse::<i64>() {
            Ok(n) if (1..=1000).contains(&n) => Ok(n),
            _ => Err(format!("jumlah log harus 1..1000: {:?}", s)),
        }
    };
    match args.len() {
        0 => Ok((50, false)),
        1 if args[0] == "-f" => Ok((50, true)),
        1 => Ok((parse_n(&args[0])?, false)),
        2 if args[1] == "-f" => Ok((parse_n(&args[0])?, true)),
        2 if args[0] == "-f" => Ok((parse_n(&args[1])?, true)),
        _ => Err("pakai: log [n] [-f] dengan n 1..1000".into()),
    }
}
/// Timestamp log CLI: "YYYY-MM-DD HH:MM:SS UTC" dari epoch detik.
/// UTC disebut eksplisit supaya tidak dikira waktu lokal; ts tidak
/// wajar (<=0 atau jauh di masa) = None, baris log tanpa timestamp
/// palsu.
fn fmt_log_ts(ts: i64) -> Option<String> {
    if ts <= 0 || ts > 4_102_444_800 { return None; } // >2100-01-01 UTC
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // Civil from days (Howard Hinnant), epoch 1970-01-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    Some(format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
                 year, m, d, secs / 3600, (secs % 3600) / 60, secs % 60))
}
fn fmt_log_row(ts: i64, provider: &str, model: &str, status: i64, latency: i64,
               key_label: &str, message: &str) -> String {
    let provider = redact_secrets(&clean(provider));
    let model = redact_secrets(&clean(model));
    let key_label = redact_secrets(&clean(key_label));
    let message = redact_secrets(&clean(message));
    let mut line = match fmt_log_ts(ts) {
        Some(stamp) => format!("[{}] [chat] provider={} model={} status={}",
                               stamp, provider, model, status),
        None => format!("[chat] provider={} model={} status={}", provider, model, status),
    };
    if !key_label.is_empty() { line.push_str(&format!(" key={}", key_label)); }
    if latency > 0 { line.push_str(&format!(" {}ms", latency)); }
    if !message.is_empty() && message != "ok" { line.push_str(&format!(" {}", message)); }
    colorize_log(&line, color())
}
fn log_cmd(args: &[String]) -> i32 {
    let (n, follow) = match parse_log_args(args) {
        Ok(v) => v,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 2; }
    };
    let Some(db) = open_db_readonly() else {
        eprintln!("{} database belum ada di {}. Jalankan server dulu sekali.",
            bad("GAGAL:"), clean(&db_path().display().to_string()));
        return 1;
    };
    let mut last_id: i64 = 0;
    {
        let mut stmt = match db.prepare(
            "SELECT id,ts,provider,model,status,latency_ms,key_label,message \
             FROM console_logs ORDER BY id DESC LIMIT ?1") {
            Ok(s) => s,
            Err(e) => { eprintln!("{} baca log: {}", bad("GAGAL:"), clean(&e.to_string())); return 1; }
        };
        let rows: Vec<(i64,i64,String,String,i64,i64,String,String)> =
            stmt.query_map(params![n], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
                .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
        if rows.is_empty() { println!("{}", dim("Belum ada log request.")); }
        for row in rows.iter().rev() {
            last_id = last_id.max(row.0);
            println!("{}", fmt_log_row(row.1, &row.2, &row.3, row.4, row.5, &row.6, &row.7));
        }
    }
    if !follow { return 0; }
    println!("{}", dim("Mengikuti log, Ctrl+C untuk berhenti."));
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let Ok(mut stmt) = db.prepare(
            "SELECT id,ts,provider,model,status,latency_ms,key_label,message \
             FROM console_logs WHERE id > ?1 ORDER BY id ASC LIMIT 200") else { continue };
        let rows: Vec<(i64,i64,String,String,i64,i64,String,String)> =
            stmt.query_map(params![last_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
                r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
                .map(|it| it.filter_map(|r| r.ok()).collect()).unwrap_or_default();
        for row in rows {
            last_id = last_id.max(row.0);
            println!("{}", fmt_log_row(row.1, &row.2, &row.3, row.4, row.5, &row.6, &row.7));
        }
    }
}

// ---------- doctor ----------
/// (aktif, istirahat, total, key sehat, key aktif) custom provider
/// saja, dari tabel custom_providers di DB: aktif bila custom aktif
/// tanpa key atau punya key sehat (enabled, tidak cooldown);
/// istirahat bila key aktif ada tapi semua cooldown. Tabel yang
/// belum ada (DB lama) = semua 0. Owner pool_keys di luar
/// custom:<id> terdaftar tidak dihitung.
fn doctor_custom_counts(db: &Connection) -> (usize, usize, usize, i64, i64) {
    let customs: Vec<(i64, bool)> = db.prepare(
        "SELECT id, enabled FROM custom_providers ORDER BY id")
        .and_then(|mut stmt| stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
        }).map(|rows| rows.filter_map(|r| r.ok()).collect()))
        .unwrap_or_default();
    let mut active = 0usize;
    let mut resting = 0usize;
    let mut healthy_keys = 0i64;
    let mut enabled_keys = 0i64;
    for (id, enabled_cp) in &customs {
        if !enabled_cp { continue; }
        let owner = format!("custom:{}", id);
        let (enabled, healthy, _) = pool_health_db(db, &owner);
        enabled_keys += enabled;
        healthy_keys += healthy;
        let total_keys: i64 = db.query_row(
            "SELECT COUNT(*) FROM pool_keys WHERE owner=?1",
            params![owner], |r| r.get(0)).unwrap_or(0);
        if total_keys == 0 || healthy > 0 { active += 1; }
        else if enabled > 0 { resting += 1; }
    }
    (active, resting, customs.len(), healthy_keys, enabled_keys)
}
/// Available KB dari output `df -kP <path>`: cari token kapasitas
/// berakhiran % yang token sebelumnya angka Available. Aman terhadap
/// filesystem/mount ber-spasi dan baris wrap df non-POSIX (baris data
/// bisa terbelah dua). None bila tidak ada pola yang meyakinkan.
fn parse_df_avail_kb(text: &str) -> Option<i64> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for i in 1..tokens.len() {
        let cap = tokens[i];
        if cap.len() >= 2 && cap.ends_with('%')
            && cap[..cap.len() - 1].bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(avail) = tokens[i - 1].parse::<i64>() {
                if avail >= 0 { return Some(avail); }
            }
        }
    }
    None
}
fn doctor_cmd() -> i32 {
    let mut problems = 0;
    let mut check = |name: &str, good: bool, detail: String| {
        let mark = if good { ok("OK  ") } else { problems += 1; bad("GAGAL") };
        println!("[{}] {:<22} {}", mark, name, clean(&detail));
    };
    check("Versi binary", true, format!("v{}", VERSION));
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "?".into());
    check("Executable", Path::new(&exe).exists(), exe);
    let dir = data_dir();
    let dir_ok = Path::new(&dir).is_dir();
    check("Folder data", dir_ok, dir.clone());
    #[cfg(unix)]
    if dir_ok {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).map(|m| m.permissions().mode() & 0o777).unwrap_or(0);
        check("Permission data", mode == 0o700, format!("{:o} (target 700)", mode));
    }
    let dbp = db_path();
    match open_db_readonly() {
        Some(db) => {
            let integrity: String = db.query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap_or_else(|_| "error".into());
            check("Database", integrity == "ok",
                  format!("{} ({})", dbp.display(), integrity));
            let key_ok = kv_get(&db, "local_api_key").map(|k| !k.is_empty()).unwrap_or(false)
                || std::env::var("ROUTER_API_KEY").map(|k| !k.is_empty()).unwrap_or(false);
            check("API key lokal", key_ok,
                if key_ok { "ada (tidak ditampilkan di doctor)".into() }
                else { "belum ada, jalan sekali untuk membuat".into() });
            // Custom provider saja: aktif = siap melayani sekarang
            // (tanpa key, atau key sehat tidak cooldown). Key enabled
            // tapi semua cooldown = istirahat, BUKAN aktif; owner di
            // luar custom terdaftar dan custom nonaktif tidak dihitung.
            let (active, resting, total, healthy_keys, enabled_keys) =
                doctor_custom_counts(&db);
            if active > 0 {
                check("Custom aktif", true, format!(
                    "{} aktif dari {} custom provider ({} istirahat), {} key sehat dari {} key aktif",
                    active, total, resting, healthy_keys, enabled_keys));
            } else if resting > 0 {
                println!("[{}] {:<22} {}", warn("INFO "), "Custom aktif", clean(&format!(
                    "0 aktif dari {} custom provider, {} istirahat (semua key cooldown), {} key aktif",
                    total, resting, enabled_keys)));
            } else if total > 0 {
                println!("[{}] {:<22} {}", warn("INFO "), "Custom aktif", clean(&format!(
                    "0 aktif dari {} custom provider (semua nonaktif atau key-nya nonaktif)",
                    total)));
            } else {
                println!("[{}] {:<22} {}", warn("INFO "), "Custom aktif",
                    "belum ada custom provider, tambahkan lewat dashboard");
            }
            let enc = kv_get(&db, "encryption_mode").unwrap_or_else(|| "none".into());
            let has_salt = kv_get(&db, "encryption_salt").is_some();
            let has_verifier = kv_get(&db, "encryption_verifier").is_some();
            let enc_detail = format!("{} (salt {}, verifier {})", enc,
                if has_salt { "ada" } else { "tidak ada" },
                if has_verifier { "ada" } else { "tidak ada" });
            if has_salt && has_verifier {
                println!("[{}] {:<22} {}", warn("INFO "),
                    "Enkripsi", clean(&format!(
                        "{}; database lama terenkripsi, dekripsi sekali lewat dashboard", enc_detail)));
            } else if enc == "argon2id-chacha20poly1305-v1" || has_salt != has_verifier {
                // Marker parsial: salt/verifier tidak lengkap. Bila semua
                // nilai sudah plaintext, start server berikutnya
                // membersihkannya otomatis; bila masih ada nilai
                // terenkripsi, restore backup lama yang utuh.
                check("Enkripsi", false, format!(
                    "{}; marker parsial, jalankan server sekali untuk pemulihan                      otomatis bila data sudah plaintext, atau restore backup                      lama yang utuh bila masih terenkripsi", enc_detail));
            } else {
                println!("[{}] {:<22} {}", dim("INFO"), "Enkripsi", clean(&enc_detail));
            }
        }
        None => check("Database", false, format!("belum ada di {}", dbp.display())),
    }
    // Health identity bila bisa: target dari pidfile saja.
    match target_state() {
        Ok(TargetState::Running(t)) if t.legacy => {
            let good = plain_health(t.port).is_some();
            check("Port / healthz", good, format!(
                "server lama pid {} identitas socket/exe/argv terverifikasi, healthz {}",
                t.pid, if good { "menjawab" } else { "diam" }));
        }
        Ok(TargetState::Running(t)) => {
            if !local_key_candidates_in(&data_dir()).is_empty() {
                match challenge_health(&t) {
                    Ok(_) => check("Port / healthz", true, format!(
                        "127.0.0.1:{} pid {} v{} proof healthz valid",
                        t.port, t.pid, t.version.as_deref().unwrap_or("?"))),
                    Err(e) => check("Port / healthz", false, e),
                }
            } else {
                println!("[{}] {:<22} {}", dim("INFO"), "Port / healthz", clean(&format!(
                    "pid {} terverifikasi socket/exe/argv; proof dilewati, key tidak terbaca",
                    t.pid)));
            }
        }
        Ok(TargetState::NoServer { .. }) => {
            check("Port / healthz", false,
                  format!("server tidak jalan di port {}", port()));
        }
        Err(e) => check("Port / healthz", false, e),
    }
    // Ruang disk lewat df tepercaya saja, timeout, argumen path canonical.
    // -P = format POSIX satu baris per filesystem (tidak wrap); parsing
    // dari token persen kapasitas, aman untuk nama filesystem/mount
    // ber-spasi. Status exit df wajib sukses, output gagal tidak dibaca.
    let df_arg = canonical_string(Path::new(&dir)).unwrap_or_else(|| dir.clone());
    let df = run_trusted("df", &["-kP", &df_arg], 5)
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok());
    match df.as_deref().and_then(parse_df_avail_kb) {
        Some(avail_kb) => {
            check("Ruang disk", avail_kb > 50 * 1024,
                format!("{:.1} MB bebas", avail_kb as f64 / 1024.0));
        }
        None => println!("[{}] {:<22} {}", dim("INFO"), "Ruang disk",
                         "df tepercaya tidak tersedia/output tidak terbaca"),
    }
    // Wake-lock: hanya info keberadaan di path tepercaya. JANGAN jalankan
    // termux-wake-lock sebagai probe, itu benar-benar mengambil wake-lock.
    let wl = trusted_bin("termux-wake-lock").is_some();
    println!("[{}] {:<22} {}", dim("INFO"), "Wake-lock",
        if wl { "termux-wake-lock tersedia, jalankan sebelum server" }
        else { "termux-wake-lock tidak ditemukan di path tepercaya (bukan Termux?)" });
    if let Some(out) = run_trusted("termux-battery-status", &[], 5) {
        if out.status.success() {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                println!("[{}] {:<22} {}% ({})", dim("INFO"), "Baterai",
                    clean(&v["percentage"].to_string()),
                    clean(v["status"].as_str().unwrap_or("?")));
            }
        }
    }
    if problems == 0 {
        println!("\n{} semua cek utama lulus.", ok("Doctor:"));
        0
    } else {
        println!("\n{} {} masalah. Perbaiki yang GAGAL di atas.", warn("Doctor:"), problems);
        1
    }
}

// ---------- VERSION samping exe ----------
fn version_path(exe: &Path) -> PathBuf {
    exe.parent().map(|p| p.join("VERSION")).unwrap_or_else(|| PathBuf::from("VERSION"))
}
fn version_bak_path(exe: &Path) -> PathBuf {
    exe.parent().map(|p| p.join("VERSION.bak")).unwrap_or_else(|| PathBuf::from("VERSION.bak"))
}
fn bak_path(exe: &Path) -> PathBuf {
    let mut s = exe.as_os_str().to_owned();
    s.push(".bak");
    PathBuf::from(s)
}
/// Ok(None) = file tidak ada. Ada tapi symlink/tidak terbaca/invalid =
/// Err (fail-closed untuk keputusan downgrade).
fn read_version_file(path: &Path) -> Result<Option<String>, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat {}: {}", path.display(), e)),
    };
    if !meta.is_file() {
        return Err(format!("{} bukan file reguler (symlink ditolak)", path.display()));
    }
    if meta.len() > 128 {
        return Err(format!("{} terlalu besar ({} byte)", path.display(), meta.len()));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("baca {}: {}", path.display(), e))?;
    // Semver persis saja: hanya newline akhir yang ditoleransi, tanpa
    // trim spasi/awalan v.
    let v = text.strip_suffix('\n').unwrap_or(&text);
    let v = v.strip_suffix('\r').unwrap_or(v).to_string();
    if parse_semver_exact(&v).is_none() {
        return Err(format!("{} isi bukan semver persis: {:?}", path.display(), clean(&v)));
    }
    Ok(Some(v))
}
fn write_version_file(exe: &Path, version: &str) -> Result<(), String> {
    if parse_semver_exact(version).is_none() {
        return Err(format!("versi tidak valid: {:?}", version));
    }
    atomic_write_file(&version_path(exe), format!("{}\n", version).as_bytes(), 0o644)
}
/// Keputusan downgrade murni: target < lantai tertinggi = tolak.
fn downgrade_rejected(target: (u64, u64, u64),
                      floors: &[(String, (u64, u64, u64))]) -> Option<String> {
    floors.iter().filter(|(_, f)| target < *f)
        .max_by_key(|(_, f)| *f)
        .map(|(label, f)| format!(
            "versi target {}.{}.{} lebih lama dari {} {}.{}.{}; downgrade ditolak",
            target.0, target.1, target.2, label, f.0, f.1, f.2))
}
/// Keputusan murni bila VERSION di samping exe target tidak ada tapi
/// binary disk ada. Versi disk hanya terbukti bila hash-nya sama persis
/// image proses berjalan kita (lantai = versi proses ini) atau image
/// server berjalan (lantai = versi health/pidfile server itu). Selain
/// itu versi disk tidak diketahui dan bisa lebih baru dari target:
/// tolak fail-closed dengan instruksi. Binary disk tidak pernah
/// di-probe untuk menebak versinya (bisa legacy yang serve).
fn missing_version_decision(exe: &Path, disk_hash: &str,
                            self_hash: Option<&str>, self_version: &str,
                            server: Option<(&str, &str)>)
    -> Result<(String, (u64, u64, u64)), String> {
    if self_hash == Some(disk_hash) {
        if let Some(v) = parse_semver_exact(self_version) {
            return Ok((format!(
                "versi proses berjalan (hash disk sama) di {}", exe.display()), v));
        }
    }
    if let Some((server_hash, server_version)) = server {
        if server_hash == disk_hash {
            if let Some(v) = parse_semver_exact(server_version) {
                return Ok((format!(
                    "versi health server berjalan (hash disk sama) di {}",
                    exe.display()), v));
            }
        }
    }
    Err(format!(
        "file VERSION tidak ada di samping {} dan versi binary disk tidak \
         bisa dibuktikan (hash-nya beda dari exe proses berjalan{}); \
         update ditolak fail-closed supaya tidak downgrade binary disk \
         yang tidak diketahui versinya, dan binary itu tidak di-probe \
         (binary lama bisa jalan sebagai serve). Periksa versi binary \
         tersebut, lalu tulis file VERSION berisi versi sebenarnya \
         (semver persis, mis. 0.6.0) di samping exe bila yakin, atau \
         jalankan update memakai binary target itu sendiri, atau \
         jalankan one-liner install resmi, kemudian coba lagi.",
        exe.display(),
        if server.is_some() { " dan server berjalan" } else { " atau tidak ada server berjalan" }))
}
/// Cek satu exe target: VERSION ada = Ok(None) (lantai dari file itu
/// ditangani pemanggil), VERSION tidak ada + binary disk tidak ada =
/// Ok(None), VERSION tidak ada + binary disk ada = lantai terbukti
/// hash atau Err fail-closed berinstruksi.
fn check_missing_version_floor(exe: &Path, self_hash: Option<&str>,
                               server: Option<(&str, &str)>)
    -> Result<Option<(String, (u64, u64, u64))>, String> {
    if read_version_file(&version_path(exe))?.is_some() {
        return Ok(None);
    }
    let meta = match std::fs::symlink_metadata(exe) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!(
            "stat binary disk {}: {}; update ditolak fail-closed",
            exe.display(), e)),
    };
    if !meta.is_file() {
        return Err(format!(
            "binary disk {} bukan file reguler dan VERSION di sampingnya \
             tidak ada; update ditolak fail-closed. Periksa exe target \
             itu, atau jalankan one-liner install resmi, kemudian coba lagi.",
            exe.display()));
    }
    let disk_hash = sha256_file(exe)?;
    missing_version_decision(exe, &disk_hash, self_hash, VERSION, server)
        .map(Some)
}
/// Lantai versi untuk anti-downgrade: VERSION CLI, versi server
/// terverifikasi bila ada, file VERSION di samping exe server/current exe.
/// File VERSION ada tapi invalid = Err. VERSION tidak ada + binary disk
/// ada + hash beda dari proses berjalan/server (atau tidak ada proses
/// server) = Err fail-closed (lihat missing_version_decision), kecuali
/// hash disk sama proses berjalan sehingga versi health/proses jadi
/// lantai. Dipanggil juga dari server dashboard sendiri: bila listener
/// port milik proses ini, itu kita.
fn download_floors() -> Result<Vec<(String, (u64, u64, u64))>, String> {
    let mut floors: Vec<(String, (u64, u64, u64))> = Vec::new();
    if let Some(v) = parse_semver_exact(VERSION) {
        floors.push(("versi CLI".into(), v));
    }
    let mut exe_paths: Vec<PathBuf> = Vec::new();
    if let Ok(cur) = std::env::current_exe() {
        if let Some(c) = canonical_string(&cur) { exe_paths.push(PathBuf::from(c)); }
    }
    let self_hash = process_image_sha256(None);
    // (hash image server berjalan, versi health/pidfile-nya)
    let mut server_image: Option<(String, String)> = None;
    let self_is_server = socket_owned_by(std::process::id(), port());
    if self_is_server {
        if let Some(h) = &self_hash {
            server_image = Some((h.clone(), VERSION.to_string()));
        }
    } else {
        match target_state()? {
            TargetState::Running(t) => {
                let server_version: Option<String> = if !t.legacy {
                    // Proof dicoba, tapi kegagalannya (key env mismatch)
                    // tidak mengunci update: identitas socket/exe/argv
                    // sudah terbukti dan versi pidfile tetap jadi lantai
                    // anti-downgrade. Key tidak dikirim di jalur ini.
                    let _ = challenge_health(&t);
                    t.version.clone()
                } else {
                    plain_health(t.port)
                        .and_then(|h| legacy_health_version(&h, None).ok())
                };
                if let Some(v) = server_version.as_deref()
                    .and_then(parse_semver_exact) {
                    floors.push((if t.legacy {
                        "versi server legacy berjalan".into()
                    } else {
                        "versi server berjalan".into()
                    }, v));
                }
                if let (Some(hash), Some(version)) =
                    (process_image_sha256(Some(t.pid)), server_version) {
                    server_image = Some((hash, version));
                }
                let p = PathBuf::from(&t.exe);
                if !exe_paths.contains(&p) { exe_paths.push(p); }
            }
            TargetState::NoServer { .. } => {}
        }
    }
    for exe in &exe_paths {
        match read_version_file(&version_path(exe))? {
            Some(v) => {
                if let Some(parsed) = parse_semver_exact(&v) {
                    floors.push((format!(
                        "file VERSION di samping {}", exe.display()), parsed));
                }
            }
            None => {
                // VERSION tidak ada: binary disk yang ada wajib terbukti
                // versinya lewat kesamaan hash, selain itu fail-closed.
                if let Some(floor) = check_missing_version_floor(
                    exe, self_hash.as_deref(),
                    server_image.as_ref()
                        .map(|(h, v)| (h.as_str(), v.as_str())))? {
                    floors.push(floor);
                }
            }
        }
    }
    Ok(floors)
}

// ---------- download trio terverifikasi ----------
pub struct Downloaded {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub version: String,
}
/// Parse SHA256SUMS: wajib hash untuk binary dan VERSION, tanpa duplikat
/// konflik. Mengembalikan (hash_binary, hash_version).
fn parse_sums(text: &str) -> Result<(String, String), String> {
    let mut bin: Option<String> = None;
    let mut ver: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        let mut it = line.split_whitespace();
        let hash = it.next().unwrap_or("").to_ascii_lowercase();
        let name = it.next().unwrap_or("").trim_start_matches('*');
        if it.next().is_some() || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("baris SHA256SUMS tidak valid: {:?}", clean(line)));
        }
        let base = name.rsplit('/').next().unwrap_or(name);
        let slot = match base {
            "nekorouter-arm64" => &mut bin,
            "VERSION" => &mut ver,
            _ => continue,
        };
        match slot {
            Some(prev) if *prev != hash => {
                return Err(format!("SHA256SUMS duplikat konflik untuk {}", base));
            }
            _ => *slot = Some(hash),
        }
    }
    match (bin, ver) {
        (Some(b), Some(v)) => Ok((b, v)),
        _ => Err("SHA256SUMS wajib memuat hash nekorouter-arm64 dan VERSION".into()),
    }
}
/// ELF64 little-endian AArch64 persis: magic, EI_CLASS=2 (64-bit),
/// EI_DATA=1 (LE), e_machine=183 (EM_AARCH64) di offset 18 LE.
/// Binary trio memang hanya arm64; ELF lain (32-bit/BE/x86_64) ditolak
/// walau hash-nya cocok SHA256SUMS.
#[cfg(test)]
fn is_elf64_le_aarch64(bytes: &[u8]) -> bool {
    bytes.len() >= 64
        && &bytes[..4] == b"\x7fELF"
        && bytes[4] == 2
        && bytes[5] == 1
        && u16::from_le_bytes([bytes[18], bytes[19]]) == 183
}
/// Verifikasi trio murni: VERSION semver persis + kedua hash cocok +
/// ELF64 LE AArch64.
fn verify_trio(version_bytes: &[u8], sums_text: &str, binary: Vec<u8>)
    -> Result<Downloaded, String> {
    let version_text = std::str::from_utf8(version_bytes)
        .map_err(|_| "VERSION bukan UTF-8".to_string())?;
    let version = version_text.strip_suffix('\n').unwrap_or(version_text);
    let version = version.strip_suffix('\r').unwrap_or(version).to_string();
    if parse_semver_exact(&version).is_none() {
        return Err(format!("VERSION bukan semver persis: {:?}", clean(&version)));
    }
    let (want_bin, want_ver) = parse_sums(sums_text)?;
    if hex_bytes(&sha256(version_bytes)) != want_ver {
        return Err("hash VERSION tidak cocok SHA256SUMS (CDN campur?)".into());
    }
    if binary.len() > 64 * 1024 * 1024
        || validate_aarch64_elf_bytes(&binary).is_err() {
        return Err("binary terunduh tidak valid (ukuran/bukan ELF64 LE AArch64 utuh dengan PT_LOAD executable + entry)".into());
    }
    let actual = hex_bytes(&sha256(&binary));
    if actual != want_bin {
        return Err("hash binary tidak cocok SHA256SUMS (CDN campur?)".into());
    }
    Ok(Downloaded { bytes: binary, sha256: actual, version })
}
/// Unduh dist/VERSION + dist/SHA256SUMS.txt + dist/nekorouter-arm64
/// sebagai trio dengan retry CDN campur. Fail-closed: VERSION/hash gagal
/// atau tidak valid = Err, downgrade = Err.
pub async fn download_verified() -> Result<Downloaded, String> {
    let floors = download_floors()?;
    let client = http_client();
    let mut last = String::new();
    for attempt in 0..3 {
        let bust = format!("?v={}-{}", now_secs(), attempt);
        let fetch = |name: &'static str, limit: usize, secs: u64| {
            let client = client.clone();
            let url = format!("https://raw.githubusercontent.com/{}/main/dist/{}{}",
                              UPDATE_REPO, name, bust);
            async move {
                let resp = client.get(&url)
                    .timeout(std::time::Duration::from_secs(secs)).send().await
                    .map_err(|e| format!("unduh {}: {}", name, redact_secrets(&e.to_string())))?;
                if !resp.status().is_success() {
                    return Err(format!("unduh {} status {}", name, resp.status()));
                }
                read_body_limited(resp, limit).await
                    .map_err(|e| format!("unduh {}: {}", name, redact_secrets(&e)))
            }
        };
        let version_bytes = match fetch("VERSION", 128, 30).await {
            Ok(b) => b, Err(e) => { last = e; continue; }
        };
        let sums_bytes = match fetch("SHA256SUMS.txt", 4 * 1024, 30).await {
            Ok(b) => b, Err(e) => { last = e; continue; }
        };
        let sums_text = match String::from_utf8(sums_bytes) {
            Ok(t) => t, Err(_) => { last = "SHA256SUMS bukan UTF-8".into(); continue; }
        };
        let binary = match fetch("nekorouter-arm64", 64 * 1024 * 1024, 180).await {
            Ok(b) => b, Err(e) => { last = e; continue; }
        };
        match verify_trio(&version_bytes, &sums_text, binary) {
            Ok(dl) => {
                let target = parse_semver_exact(&dl.version).unwrap();
                if let Some(msg) = downgrade_rejected(target, &floors) {
                    return Err(msg);
                }
                return Ok(dl);
            }
            Err(e) => {
                last = e;
                // Trio hash-konsisten tapi VERSION invalid sudah ditolak di
                // verify_trio; mismatch hash bisa CDN campur -> retry.
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            }
        }
    }
    Err(format!("{}. Update dibatalkan (fail-closed). Coba lagi sebentar, \
                 atau jalankan one-liner install.", clean(&last)))
}

/// Metadata trio saja (VERSION + SHA256SUMS, tanpa binary): cukup untuk
/// tahu versi target + hash binary yang akan dipasang server. Jalur
/// update lewat server memakai ini supaya binary TIDAK diunduh dua
/// kali (CLI unduh, lalu server unduh lagi); server mengunduh binary
/// sekali dan memverifikasi trio penuh di sisinya.
pub struct UpdateMeta {
    pub version: String,
    pub sha256: String,
}
pub async fn download_update_metadata() -> Result<UpdateMeta, String> {
    let floors = download_floors()?;
    let client = http_client();
    let mut last = String::new();
    for attempt in 0..3 {
        let bust = format!("?v={}-{}", now_secs(), attempt);
        let fetch = |name: &'static str, limit: usize| {
            let client = client.clone();
            let url = format!("https://raw.githubusercontent.com/{}/main/dist/{}{}",
                              UPDATE_REPO, name, bust);
            async move {
                let resp = client.get(&url)
                    .timeout(std::time::Duration::from_secs(30)).send().await
                    .map_err(|e| format!("unduh {}: {}", name, redact_secrets(&e.to_string())))?;
                if !resp.status().is_success() {
                    return Err(format!("unduh {} status {}", name, resp.status()));
                }
                read_body_limited(resp, limit).await
                    .map_err(|e| format!("unduh {}: {}", name, redact_secrets(&e)))
            }
        };
        let version_bytes = match fetch("VERSION", 128).await {
            Ok(b) => b, Err(e) => { last = e; continue; }
        };
        let sums_bytes = match fetch("SHA256SUMS.txt", 4 * 1024).await {
            Ok(b) => b, Err(e) => { last = e; continue; }
        };
        let parsed = (|| -> Result<UpdateMeta, String> {
            let sums_text = String::from_utf8(sums_bytes)
                .map_err(|_| "SHA256SUMS bukan UTF-8".to_string())?;
            let version_text = std::str::from_utf8(&version_bytes)
                .map_err(|_| "VERSION bukan UTF-8".to_string())?;
            let version = version_text.strip_suffix('\n').unwrap_or(version_text);
            let version = version.strip_suffix('\r').unwrap_or(version).to_string();
            if parse_semver_exact(&version).is_none() {
                return Err(format!("VERSION bukan semver persis: {:?}", clean(&version)));
            }
            let (want_bin, want_ver) = parse_sums(&sums_text)?;
            if hex_bytes(&sha256(&version_bytes)) != want_ver {
                return Err("hash VERSION tidak cocok SHA256SUMS (CDN campur?)".into());
            }
            Ok(UpdateMeta { version, sha256: want_bin })
        })();
        match parsed {
            Ok(meta) => {
                let target = parse_semver_exact(&meta.version).unwrap();
                if let Some(msg) = downgrade_rejected(target, &floors) {
                    return Err(msg);
                }
                return Ok(meta);
            }
            Err(e) => {
                last = e;
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
            }
        }
    }
    Err(format!("{}. Update dibatalkan (fail-closed). Coba lagi sebentar, \
                 atau jalankan one-liner install.", clean(&last)))
}

// ---------- ganti exe atomik + backup ----------
struct StagedReplace {
    new_tmp: PathBuf,
    bak_tmp: PathBuf,
    exe: PathBuf,
    old_version_file: Option<String>,
    /// Versi binary lama yang benar-benar diganti (isi .bak), dibuktikan
    /// saat stage: hash .bak sama image proses ini = VERSION, sama image
    /// server berjalan = versi health/pidfile server itu (jalur legacy),
    /// selain itu file VERSION lama. None = tidak terbukti; metadata
    /// tidak ditulis mengarang dan VERSION.bak stale dihapus.
    backup_version: Option<String>,
    version_committed: std::cell::Cell<bool>,
    exe_replaced: std::cell::Cell<bool>,
}
/// Tentukan versi isi backup secara terbukti (lihat backup_version).
/// Bukti hash menang atas klaim file VERSION.
fn determine_backup_version(version_file: Option<&str>,
                            bak_hash: Option<&str>,
                            self_hash: Option<&str>,
                            running: Option<(&str, &str)>)
    -> Option<String> {
    if bak_hash.is_some() && bak_hash == self_hash {
        return Some(VERSION.to_string());
    }
    if let (Some(bak), Some((running_hash, running_version))) =
        (bak_hash, running) {
        if bak == running_hash
            && parse_semver_exact(running_version).is_some() {
            return Some(running_version.to_string());
        }
    }
    version_file.filter(|v| parse_semver_exact(v).is_some())
        .map(|v| v.to_string())
}
/// Tulis DATA_DIR/update-backup.json {version,sha256,exe,bak} atomik
/// mode 600, format persis yang dibaca dashboard untuk rollback tanpa
/// probe. version = versi isi .bak, sha256 = hash isi .bak saat ini.
fn write_update_backup_metadata(data_dir: &str, version: &str,
                                exe: &Path, bak: &Path)
    -> Result<(), String> {
    if parse_semver_exact(version).is_none() {
        return Err(format!("versi backup tidak valid: {:?}", version));
    }
    let hash = sha256_file(bak)?;
    let body = json!({"version": version, "sha256": hash,
        "exe": exe.to_string_lossy(), "bak": bak.to_string_lossy()})
        .to_string();
    atomic_write_file(&Path::new(data_dir).join("update-backup.json"),
                      body.as_bytes(), 0o600)
}
/// Stage binary baru + backup exe lama sebagai tmp unik di direktori exe,
/// sebelum server dihentikan. Kegagalan di sini tidak mengganggu server.
/// running = (pid, versi) server berjalan yang exe-nya diganti, untuk
/// membuktikan versi backup legacy lewat kesamaan hash image.
fn stage_replace(exe: &Path, new_bytes: &[u8],
                 running: Option<(u32, &str)>)
    -> Result<StagedReplace, String> {
    let dir = exe.parent().ok_or_else(|| format!("exe tanpa direktori: {}", exe.display()))?;
    let old_version_file = read_version_file(&version_path(exe))?;
    // VERSION.bak yang ada wajib valid sebelum operasi apa pun.
    let _ = read_version_file(&version_bak_path(exe))?;
    let new_tmp = write_tmp_unique(dir, "nekorouter-new", new_bytes, 0o755)?;
    let bak_tmp = match stage_copy(exe, dir, "nekorouter-bak", 0o755) {
        Ok(p) => p,
        Err(e) => { let _ = std::fs::remove_file(&new_tmp); return Err(e); }
    };
    let bak_hash = sha256_file(&bak_tmp).ok();
    let self_hash = process_image_sha256(None);
    let running_image = running.and_then(|(pid, version)| {
        process_image_sha256(Some(pid)).map(|h| (h, version.to_string()))
    });
    let backup_version = determine_backup_version(
        old_version_file.as_deref(), bak_hash.as_deref(),
        self_hash.as_deref(),
        running_image.as_ref().map(|(h, v)| (h.as_str(), v.as_str())))
        // Klaim VERSION diverifikasi probe isi backup: hasil probe
        // menang; klaim >=0.9 yang gagal probe = versi backup tidak
        // terbukti (VERSION.bak stale dihapus, metadata tidak
        // ditulis mengarang), bukan dipercaya membabi buta.
        .and_then(|claim| {
            probe_claimed_version(&bak_tmp, &claim, &data_dir(), port()).ok()
        });
    Ok(StagedReplace { new_tmp, bak_tmp, exe: exe.to_path_buf(),
                       old_version_file, backup_version,
                       version_committed: std::cell::Cell::new(false),
                       exe_replaced: std::cell::Cell::new(false) })
}
impl StagedReplace {
    fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.new_tmp);
        let _ = std::fs::remove_file(&self.bak_tmp);
    }
    /// Probe binary staged bisa jalan `version` dan output v target,
    /// sebelum commit/stop. Arch beda host = probe dilewati (di Termux
    /// arm64 binary trio arm64 selalu ter-probe). Gagal = jangan commit.
    fn probe_new_version(&self, target_version: &str, dir: &str, port_num: u16)
        -> Result<(), String> {
        probe_binary_version_expected(&self.new_tmp, target_version, dir, port_num)
            .map_err(|e| format!("binary baru staged gagal probe, commit dibatalkan: {}", e))
    }
    /// Commit: backup -> .bak, versi isi .bak -> VERSION.bak (ditulis
    /// walau VERSION lama tidak ada, mis. backup legacy; hapus stale
    /// hanya bila versi backup tidak terbukti), VERSION baru, binary
    /// baru -> exe, terakhir metadata DATA_DIR/update-backup.json
    /// atomik 600 supaya rollback dashboard mengenal .bak (termasuk
    /// legacy) tanpa probe. Gagal tulis metadata TIDAK membatalkan
    /// update yang sudah sukses: hanya peringatan, VERSION.bak tetap
    /// sudah ditulis. Kegagalan tulis VERSION terjadi SEBELUM exe
    /// terganti; pemanggil memulihkan VERSION lama dan men-start
    /// server lama.
    fn commit(&self, new_version: &str, data_dir: &str)
        -> Result<(), String> {
        let bak = bak_path(&self.exe);
        rename_fsync(&self.bak_tmp, &bak)?;
        match &self.backup_version {
            Some(v) => atomic_write_file(&version_bak_path(&self.exe),
                                         format!("{}\n", v).as_bytes(), 0o644)?,
            None => {
                let vb = version_bak_path(&self.exe);
                if vb.exists() || std::fs::symlink_metadata(&vb).is_ok() {
                    let _ = std::fs::remove_file(&vb);
                    if let Some(d) = self.exe.parent() { fsync_dir(d); }
                }
            }
        }
        write_version_file(&self.exe, new_version)?;
        self.version_committed.set(true);
        rename_fsync(&self.new_tmp, &self.exe)?;
        self.exe_replaced.set(true);
        // Sesudah commit sukses: metadata backup. Kegagalan di sini
        // hanya peringatan, update tetap sukses.
        let metadata = match &self.backup_version {
            Some(v) => write_update_backup_metadata(
                data_dir, v, &self.exe, &bak),
            None => Err(
                "versi binary backup tidak terbukti, metadata tidak ditulis \
                 mengarang".into()),
        };
        if let Err(e) = metadata {
            eprintln!("{} tulis metadata backup {} gagal: {}. Update tetap \
                       sukses dan VERSION.bak tetap ditulis; rollback \
                       dashboard mungkin perlu probe backup.",
                      warn("PERINGATAN:"),
                      clean(&Path::new(data_dir)
                          .join("update-backup.json").display().to_string()),
                      clean(&e));
        }
        Ok(())
    }
    /// Pulihkan file VERSION lama sesudah commit gagal sebelum exe terganti.
    fn restore_version_file(&self) {
        match &self.old_version_file {
            Some(v) => { let _ = write_version_file(&self.exe, v); }
            None => {
                let vp = version_path(&self.exe);
                if std::fs::symlink_metadata(&vp).is_ok() {
                    let _ = std::fs::remove_file(&vp);
                    if let Some(d) = self.exe.parent() { fsync_dir(d); }
                }
            }
        }
    }
}
/// Expected version rollback dari VERSION.bak, divalidasi SEBELUM rename
/// apa pun. Bila VERSION.bak >= 0.9 dan arch sama host, binary bak
/// di-probe `version` dan hasil probe menang atas file yang mungkin
/// basi. Probe selalu terisolasi temp/env_clear/port bebas, jadi isi
/// .bak yang ternyata legacy hanya serve di temp lalu gagal bersih
/// tanpa menyentuh data asli. Legacy yang diakui file tidak di-probe;
/// expected legacy diverifikasi lewat health polos saat start.
fn rollback_expected_version(exe: &Path, bak: &Path, dir: &str, port_num: u16)
    -> Result<Option<String>, String> {
    let file_version = read_version_file(&version_bak_path(exe))?;
    if let Some(v) = &file_version {
        // Hasil probe menang atas VERSION.bak, termasuk klaim
        // legacy yang ternyata binary >=0.9. Jalur pemulihan ini
        // best-effort: probe gagal untuk klaim >=0.9 tetap memakai
        // file supaya start pemulihan tidak terhalang.
        match probe_claimed_version(bak, v, dir, port_num) {
            Ok(probed) => return Ok(Some(probed)),
            Err(e) => eprintln!(
                "[rollback] probe binary backup gagal ({}); pakai VERSION.bak v{}",
                clean(&e), v),
        }
    }
    Ok(file_version)
}
/// Rollback exe dari .bak + VERSION dari expected/VERSION.bak (atau hapus
/// VERSION bila dulu tidak ada). VERSION.bak dibaca/divalidasi sebelum
/// rename; sesudah exe terganti fungsi ini TIDAK error lagi (tulis
/// VERSION best-effort) supaya pemanggil selalu lanjut men-start server.
fn rollback_exe_files(exe: &Path, bak: &Path, expected: Option<&str>)
    -> Result<Option<String>, String> {
    // .bak ELF terpotong/salah arch tidak pernah ditukar masuk,
    // walau expected legacy: exe yang masih utuh tidak dihancurkan
    // file rusak/arch lain.
    validate_executable_elf_file(bak).map_err(|e| format!(
        "binary backup {} bukan ELF utuh host ini ({}); rollback \
         ditolak, exe tidak diganti", bak.display(), e))?;
    let dir = exe.parent().ok_or_else(|| format!("exe tanpa direktori: {}", exe.display()))?;
    // Baca/validasi VERSION.bak sebelum menyentuh exe.
    let bak_version = match expected {
        Some(v) => {
            if parse_semver_exact(v).is_none() {
                return Err(format!("expected rollback version tidak valid: {:?}", v));
            }
            let _ = read_version_file(&version_bak_path(exe))?;
            Some(v.to_string())
        }
        None => read_version_file(&version_bak_path(exe))?,
    };
    let tmp = stage_copy(bak, dir, "nekorouter-rollback", 0o755)?;
    if let Err(e) = rename_fsync(&tmp, exe) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Exe sudah terganti: jangan error dari sini, start harus tetap jalan.
    match &bak_version {
        Some(v) => {
            if let Err(e) = write_version_file(exe, v) {
                eprintln!("[rollback] tulis VERSION v{} gagal sesudah exe terganti: {}; start tetap dilanjutkan",
                          v, clean(&e.to_string()));
            }
        }
        None => {
            let vp = version_path(exe);
            if std::fs::symlink_metadata(&vp).is_ok() {
                if let Err(e) = std::fs::remove_file(&vp) {
                    eprintln!("[rollback] hapus VERSION gagal sesudah exe terganti: {}; start tetap dilanjutkan",
                              clean(&e.to_string()));
                } else {
                    fsync_dir(dir);
                }
            }
        }
    }
    Ok(bak_version)
}

// ---------- update CLI ----------
/// Tunggu server baru sesudah apply dashboard: pid berubah, versi target,
/// proof healthz valid, stabil 3 detik.
fn wait_new_server(old_pid: u32, old_start: &str, target_version: &str, secs: u64)
    -> Result<Target, String> {
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    let mut stable: Option<(u32, String, Instant)> = None;
    let mut last = String::from("server baru belum muncul");
    loop {
        match target_state() {
            Ok(TargetState::Running(t)) => {
                if t.pid == old_pid && t.start_time == old_start {
                    last = "server lama masih jalan".into();
                    stable = None;
                } else if t.version.as_deref() == Some(target_version) && !t.legacy {
                    match challenge_health(&t) {
                        Ok(_) => match &stable {
                            Some((pid, start, since)) if *pid == t.pid
                                && *start == t.start_time => {
                                if since.elapsed() >= std::time::Duration::from_secs(3) {
                                    return Ok(t);
                                }
                            }
                            _ => stable = Some((t.pid, t.start_time.clone(), Instant::now())),
                        },
                        Err(e) => { last = e; stable = None; }
                    }
                } else {
                    // Pid berubah tapi versi bukan target: rollback terjadi.
                    return Err(format!(
                        "server sesudah update versi {} (pid {}), bukan target {}; \
                         kemungkinan rollback supervisor. Cek update-result.json di DATA_DIR.",
                        t.version.as_deref().unwrap_or("lama"), t.pid, target_version));
                }
            }
            Ok(TargetState::NoServer { .. }) => { last = "server belum hidup lagi".into(); stable = None; }
            Err(e) => { last = e; stable = None; }
        }
        if Instant::now() >= deadline {
            return Err(format!("server baru v{} tidak terverifikasi dalam {} detik ({})",
                               target_version, secs, clean(&last)));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
async fn update_cmd() -> i32 {
    let lock = match acquire_operation_lock("update") {
        Ok(l) => l,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let state = match target_state() {
        Ok(s) => s,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    match state {
        TargetState::Running(t) if !t.legacy => {
            // Proof gagal (key env mismatch) bukan jalan buntu: update
            // langsung download/stage/stop-SIGTERM/commit/start tanpa
            // mengirim key, identitas proses tetap terverifikasi.
            match challenge_health(&t) {
                Ok(_) => update_via_server(lock, &t).await,
                Err(e) => {
                    eprintln!("{} proof healthz gagal ({}); update langsung tanpa mengirim key.",
                              warn("PERINGATAN:"), clean(&e));
                    update_direct(&t, lock.token()).await
                }
            }
        }
        TargetState::Running(t) => update_direct(&t, lock.token()).await,
        TargetState::NoServer { stale } => update_offline(stale.as_ref()).await,
    }
}
/// Server baru: CLI hanya mengambil metadata trio (VERSION+hash, tanpa
/// binary), proof, kirim apply dengan key terbukti + token lock (server
/// adopt token yang sama, supervisor takeover), server mengunduh
/// binary SEKALI dan memverifikasi trio penuh, lalu CLI verifikasi
/// server baru. 409 = gagal jelas: lock TIDAK dilepas untuk retry
/// tanpa token. already_latest hanya sukses bila proses berjalan DAN
/// hash exe disk sama target; selain itu gagal jujur tanpa restart
/// (restart disk-sudah-target ditangani server sebagai restarting,
/// bukan already_latest).
async fn update_via_server(lock: OperationLock, target: &Target) -> i32 {
    if let Err(e) = challenge_health(target) {
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    println!("Mengecek versi terbaru (metadata saja; server yang mengunduh binary sekali)...");
    let meta = match download_update_metadata().await {
        Ok(m) => m,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Revalidasi + proof sesaat sebelum mengirim key; key yang dikirim
    // hanya key yang barusan terbukti cocok proof.
    let target = match target_state() {
        Ok(TargetState::Running(t)) if t.pid == target.pid
            && t.start_time == target.start_time => t,
        _ => {
            eprintln!("{} identitas server berubah sebelum update; dibatalkan, key tidak dikirim.",
                      bad("GAGAL:"));
            return 1;
        }
    };
    let key = match challenge_health_proved_in(&target, &data_dir()) {
        Ok((_, k)) => k,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Timeout jujur: unduhan server terburuk 3 percobaan trio
    // (30+30+180 detik) + jeda, jadi tunggu sampai 15 menit sebelum
    // menyebut timeout; timeout pun belum tentu gagal.
    const APPLY_TIMEOUT_MS: u64 = 900_000;
    println!("Meminta server update ke v{} (unduhan bisa lama, batas tunggu 15 menit)...",
             meta.version);
    let apply_started = Instant::now();
    let resp = http_local_port(target.port, "POST", "/api/update/apply",
                               Some(&key), Some(lock.token()), APPLY_TIMEOUT_MS);
    match resp {
        Some((409, body)) => {
            eprintln!("{} update ditolak server (409 konflik operasi): {}. \
                       Lock tidak dilepas dan permintaan tidak diulangi tanpa token; \
                       tunggu operasi lain selesai lalu coba lagi.",
                      bad("GAGAL:"),
                      clean(&redact_secrets(&body.chars().take(300).collect::<String>())));
            1
        }
        Some((200, body)) => {
            let v: Value = serde_json::from_str(&body).unwrap_or(json!({}));
            if v["already_latest"].as_bool().unwrap_or(false) {
                let exe_hash = sha256_file(Path::new(&target.exe)).unwrap_or_default();
                if target.version.as_deref() == Some(meta.version.as_str())
                    && exe_hash == meta.sha256 {
                    println!("{} sudah versi terbaru (v{}), hash exe cocok. \
                              Tidak ada binary diganti dan server tidak restart.",
                             ok("OK"), meta.version);
                    return 0;
                }
                eprintln!("{} server klaim already_latest tapi proses berjalan v{} / \
                           hash exe disk tidak cocok target v{}; tidak dianggap sukses \
                           dan tidak ada restart yang diklaim/dilakukan CLI. \
                           Cek ./nekorouter status, lalu coba update lagi.",
                          bad("GAGAL:"), target.version.as_deref().unwrap_or("?"),
                          meta.version);
                return 1;
            }
            println!("Binary baru terpasang, menunggu server baru terverifikasi...");
            match wait_new_server(target.pid, &target.start_time, &meta.version, 120) {
                Ok(t) => {
                    println!("{} update selesai, server jalan v{} (PID {}).",
                             ok("OK"), meta.version, t.pid);
                    0
                }
                Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); 1 }
            }
        }
        Some((status, body)) => {
            eprintln!("{} update ditolak server ({}): {}", bad("GAGAL:"), status,
                      clean(&redact_secrets(&body.chars().take(300).collect::<String>())));
            1
        }
        None => {
            let timed_out = apply_started.elapsed()
                >= std::time::Duration::from_millis(APPLY_TIMEOUT_MS - 5_000);
            if timed_out {
                eprintln!("{} batas tunggu 15 menit tercapai; update BELUM TENTU gagal, \
                           server mungkin masih mengunduh atau restart. Menunggu \
                           verifikasi server baru 2 menit lagi...",
                          warn("PERINGATAN:"));
            }
            match wait_new_server(target.pid, &target.start_time, &meta.version, 120) {
                Ok(t) => {
                    println!("{} update selesai, server jalan v{} (PID {}).",
                             ok("OK"), meta.version, t.pid);
                    0
                }
                Err(e) => {
                    if timed_out {
                        eprintln!("{} hasil update belum diketahui sesudah timeout dan {}. \
                                   Jangan update ulang dulu: cek ./nekorouter status \
                                   dan update-result.json di DATA_DIR.",
                                  bad("GAGAL:"), clean(&e));
                    } else {
                        eprintln!("{} server tidak menjawab permintaan update dan {}.",
                                  bad("GAGAL:"), clean(&e));
                    }
                    1
                }
            }
        }
    }
}
/// Update langsung tanpa endpoint server: server legacy, atau server baru
/// yang proof-nya gagal karena key mismatch. Download trio, stage+probe,
/// stop terverifikasi (SIGTERM tanpa key bila perlu), commit atomik,
/// start versi target; gagal -> rollback backup + VERSION lama, start
/// mode lama (legacy bila binary lama legacy) dan verifikasi.
async fn update_direct(target: &Target, lock_token: &str) -> i32 {
    println!("Update lewat unduh langsung terverifikasi SHA256...");
    // Versi/mode pemulihan ditangkap sebelum stop.
    let (recovery_version, recovery_mode) = if target.legacy {
        (plain_health(target.port)
            .and_then(|h| legacy_health_version(&h, None).ok()),
         StartMode::Legacy)
    } else {
        (target.version.clone(), StartMode::New)
    };
    let dl = match download_verified().await {
        Ok(d) => d,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let exe = PathBuf::from(&target.exe);
    // Binary disk sudah persis target: jangan replace dan jangan timpa
    // .bak lama (rollback ke versi sebelumnya harus tetap hidup).
    if sha256_file(&exe).map(|h| h == dl.sha256).unwrap_or(false) {
        if recovery_version.as_deref() == Some(dl.version.as_str()) {
            println!("{} sudah versi terbaru (v{}), hash exe cocok. \
                      Tidak ada binary diganti, backup lama tidak disentuh, \
                      server tidak restart.", ok("OK"), dl.version);
            return 0;
        }
        println!("Binary di disk sudah v{}, proses masih v{}. Restart saja, \
                  backup lama tidak disentuh...",
                 dl.version, recovery_version.as_deref().unwrap_or("?"));
        if !is_legacy_version(&dl.version) {
            if let Err(e) = probe_binary_version_expected(
                &exe, &dl.version, &data_dir(), port()) {
                eprintln!("{} {} Restart dibatalkan, server tidak disentuh.",
                          bad("GAGAL:"), clean(&e));
                return 1;
            }
        }
        if let Err(e) = write_version_file(&exe, &dl.version) {
            eprintln!("{} tulis VERSION gagal: {}. Restart dibatalkan, server tidak disentuh.",
                      bad("GAGAL:"), clean(&e));
            return 1;
        }
        match target_state() {
            Ok(TargetState::Running(t)) if t.pid == target.pid
                && t.start_time == target.start_time => {}
            _ => {
                eprintln!("{} identitas server berubah sebelum restart; dibatalkan.",
                          bad("GAGAL:"));
                return 1;
            }
        }
        if let Err(e) = stop_locked(&data_dir(), port(), Some(lock_token)) {
            eprintln!("{} {}", bad("GAGAL:"), clean(&e));
            return 1;
        }
        return match start_background_verified(&exe, Some(&dl.version)) {
            Ok(pid) => {
                println!("{} update selesai, server jalan v{} (PID {}).",
                         ok("OK"), dl.version, pid);
                0
            }
            Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); 1 }
        };
    }
    // Versi backup dibuktikan dari hash image server berjalan (legacy
    // tanpa VERSION tetap dikenal metadata/VERSION.bak sesudah commit).
    let staged = match stage_replace(&exe, &dl.bytes,
        recovery_version.as_deref().map(|v| (target.pid, v))) {
        Ok(s) => s,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Binary baru wajib bisa jalan `version` v target sebelum server
    // dihentikan (arch sama host; Termux arm64 selalu ter-probe).
    if let Err(e) = staged.probe_new_version(&dl.version, &data_dir(), port()) {
        staged.cleanup();
        eprintln!("{} {} Server tidak disentuh.", bad("GAGAL:"), clean(&e));
        return 1;
    }
    match target_state() {
        Ok(TargetState::Running(t)) if t.pid == target.pid
            && t.start_time == target.start_time && t.legacy == target.legacy => {}
        _ => {
            staged.cleanup();
            eprintln!("{} identitas server berubah; update dibatalkan, server tidak disentuh.",
                      bad("GAGAL:"));
            return 1;
        }
    }
    if let Err(e) = stop_locked(&data_dir(), port(), Some(lock_token)) {
        staged.cleanup();
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    let start_recovery = |exe: &Path| start_background_verified_mode_in(
        exe, recovery_version.as_deref(), recovery_mode, &data_dir(), port());
    if let Err(e) = staged.commit(&dl.version, &data_dir()) {
        eprintln!("{} ganti binary gagal sesudah stop: {}. Memulihkan server lama...",
                  bad("GAGAL:"), clean(&e));
        if staged.exe_replaced.get() {
            let expected = rollback_expected_version(
                &exe, &bak_path(&exe), &data_dir(), port())
                .ok().flatten().or_else(|| recovery_version.clone());
            let _ = rollback_exe_files(&exe, &bak_path(&exe), expected.as_deref());
        } else if staged.version_committed.get() {
            staged.restore_version_file();
        }
        staged.cleanup();
        return match start_recovery(&exe) {
            Ok(pid) => {
                eprintln!("Server lama pulih dan jalan lagi (PID {}).", pid);
                1
            }
            Err(e2) => {
                eprintln!("{} pemulihan server lama gagal: {}", bad("GAGAL:"), clean(&e2));
                1
            }
        };
    }
    println!("{} binary v{} terpasang (backup lama: {}).",
             ok("OK"), dl.version, clean(&bak_path(&exe).display().to_string()));
    match start_background_verified(&exe, Some(&dl.version)) {
        Ok(pid) => {
            println!("{} server jalan lagi v{} (PID {}).", ok("OK"), dl.version, pid);
            0
        }
        Err(e) => {
            eprintln!("{} server baru gagal verifikasi: {}. Rollback...",
                      bad("GAGAL:"), clean(&e));
            // Expected rollback dari VERSION.bak/probe bak sebelum rename;
            // rollback file gagal pun start pemulihan tetap dicoba.
            let expected = match rollback_expected_version(
                &exe, &bak_path(&exe), &data_dir(), port()) {
                Ok(v) => v.or_else(|| recovery_version.clone()),
                Err(e2) => {
                    eprintln!("{} VERSION.bak tidak valid: {}", bad("GAGAL:"), clean(&e2));
                    recovery_version.clone()
                }
            };
            if let Err(e2) = rollback_exe_files(
                &exe, &bak_path(&exe), expected.as_deref()) {
                eprintln!("{} rollback file gagal: {}. Start pemulihan tetap dicoba.",
                          bad("GAGAL:"), clean(&e2));
            }
            match start_background_verified_mode_in(
                &exe, expected.as_deref(),
                if recovery_mode == StartMode::Legacy
                    || expected.as_deref().map(is_legacy_version).unwrap_or(false) {
                    StartMode::Legacy
                } else { recovery_mode },
                &data_dir(), port()) {
                Ok(pid) => eprintln!(
                    "Rollback berhasil, server lama jalan lagi (PID {}).", pid),
                Err(e2) => eprintln!(
                    "{} rollback gagal jalan: {}. Manual: cp {} {}",
                    bad("GAGAL:"), clean(&e2),
                    clean(&bak_path(&exe).display().to_string()),
                    clean(&exe.display().to_string())),
            }
            1
        }
    }
}
/// Target exe update offline: pidfile stale yang menunjuk exe beda tidak
/// boleh membuat current_exe diganti membabi buta. Exe pidfile yang
/// terverifikasi file executable menjadi target; tidak terverifikasi =
/// error. Tanpa exe pidfile (stale legacy/tidak ada) target current_exe.
fn offline_target_exe(stale: Option<&Pidfile>, current_exe: &Path)
    -> Result<PathBuf, String> {
    let current = validate_executable_file(current_exe)?;
    if let Some(pf) = stale {
        if let Some(stale_exe) = &pf.exe {
            let verified = validate_executable_file(Path::new(stale_exe))
                .map_err(|e| format!(
                    "pidfile stale menunjuk exe {} yang tidak terverifikasi ({}); \
                     current_exe {} tidak diganti membabi buta. Periksa DATA_DIR/PORT \
                     atau hapus pidfile stale manual bila yakin.",
                    clean(stale_exe), clean(&e), current.display()))?;
            return Ok(verified);
        }
    }
    Ok(current)
}
/// Tidak ada server: ganti exe target terverifikasi, backup/rename/
/// VERSION, tidak start. Binary staged di-probe sebelum commit.
async fn update_offline(stale: Option<&Pidfile>) -> i32 {
    let current = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => { eprintln!("{} current_exe tidak diketahui: {}", bad("GAGAL:"), e); return 1; }
    };
    let exe = match offline_target_exe(stale, &current) {
        Ok(e) => e,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Exe target bisa beda dari current_exe (pidfile stale): VERSION
    // tidak ada di sampingnya + hash disk beda dari proses ini = tolak
    // fail-closed berinstruksi sebelum unduh, tanpa probe binary disk.
    if let Err(e) = check_missing_version_floor(
        &exe, process_image_sha256(None).as_deref(), None) {
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    println!("Mengunduh binary terbaru terverifikasi SHA256...");
    let dl = match download_verified().await {
        Ok(d) => d,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Lantai VERSION di samping exe target (bisa beda dari current_exe).
    match read_version_file(&version_path(&exe)) {
        Ok(Some(v)) => {
            if let (Some(target_v), Some(file_v)) =
                (parse_semver_exact(&dl.version), parse_semver_exact(&v)) {
                if target_v < file_v {
                    eprintln!("{} versi target {} lebih lama dari VERSION {} di samping {}; downgrade ditolak.",
                              bad("GAGAL:"), dl.version, v, exe.display());
                    return 1;
                }
            }
        }
        Ok(None) => {}
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    }
    // Binary disk sudah persis target: jangan replace, .bak lama
    // (rollback ke versi sebelumnya) tidak boleh tertimpa salinan
    // versi yang sama.
    if sha256_file(&exe).map(|h| h == dl.sha256).unwrap_or(false) {
        if read_version_file(&version_path(&exe)).ok().flatten().as_deref()
            != Some(dl.version.as_str()) {
            let _ = write_version_file(&exe, &dl.version);
        }
        if let Some(s) = stale { remove_stale_pidfile(&data_dir(), s); }
        println!("{} sudah versi terbaru (v{}) di {}, hash exe cocok. \
                  Tidak ada binary diganti dan backup lama tidak disentuh.",
                 ok("OK"), dl.version, clean(&exe.display().to_string()));
        println!("Jalankan: termux-wake-lock && ./nekorouter");
        return 0;
    }
    let staged = match stage_replace(&exe, &dl.bytes, None) {
        Ok(s) => s,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    if let Err(e) = staged.probe_new_version(&dl.version, &data_dir(), port()) {
        staged.cleanup();
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    if let Err(e) = staged.commit(&dl.version, &data_dir()) {
        eprintln!("{} {}", bad("GAGAL:"), clean(&e));
        if staged.exe_replaced.get() {
            let expected = rollback_expected_version(
                &exe, &bak_path(&exe), &data_dir(), port()).ok().flatten();
            let _ = rollback_exe_files(&exe, &bak_path(&exe), expected.as_deref());
        } else if staged.version_committed.get() {
            staged.restore_version_file();
        }
        staged.cleanup();
        return 1;
    }
    if let Some(s) = stale { remove_stale_pidfile(&data_dir(), s); }
    println!("{} binary v{} terpasang di {} (backup lama: {}).",
             ok("OK"), dl.version, clean(&exe.display().to_string()),
             clean(&bak_path(&exe).display().to_string()));
    println!("Jalankan: termux-wake-lock && ./nekorouter");
    0
}


// ---------- rollback manual CLI ----------
// `rollback`: tukar exe <-> .bak (reversibel, rollback lagi kembali),
// VERSION/VERSION.bak/metadata mengikuti isi file sesudah tukar.
// Versi isi .bak dibuktikan: metadata hash-cocok, else VERSION.bak
// (legacy tidak di-probe, >=0.9 wajib lulus probe terisolasi), else
// probe .bak. Versi binary disk juga wajib terbukti sebelum tukar,
// supaya VERSION.bak/metadata sesudahnya tidak mengarang. Server
// jalan: stop terverifikasi, tukar, start versi backup terverifikasi;
// start gagal = tukar balik + start versi semula. Server tidak jalan:
// tukar saja, tidak auto-start. Disk sudah isi backup: tidak ada yang
// diganti; restart hanya bila proses masih versi lain.
fn metadata_bak_version(dir: &str, bak_hash: &str) -> Option<String> {
    let path = Path::new(dir).join("update-backup.json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > 64 * 1024 { return None; }
    let raw = std::fs::read(&path).ok()?;
    if raw.len() > 64 * 1024 { return None; }
    let v: Value = serde_json::from_slice(&raw).ok()?;
    let recorded = v["sha256"].as_str()?;
    if recorded.len() != 64
        || !recorded.bytes().all(|b| b.is_ascii_hexdigit())
        || !ct_eq(&recorded.to_ascii_lowercase(), &bak_hash.to_ascii_lowercase()) {
        return None;
    }
    v["version"].as_str()
        .filter(|x| parse_semver_exact(x).is_some())
        .map(|x| x.to_string())
}
fn resolve_rollback_expected(exe: &Path, bak: &Path, dir: &str, port_num: u16)
    -> Result<String, String> {
    validate_executable_elf_file(bak).map_err(|e| format!(
        "binary backup {} bukan ELF utuh host ini ({}); rollback \
         ditolak walau metadata/VERSION.bak mengklaim versi legacy, \
         tidak ada yang diganti", bak.display(), e))?;
    let bak_hash = sha256_file(bak)?;
    if let Some(v) = metadata_bak_version(dir, &bak_hash) {
        // Hash cocok saja tidak membuktikan versi di metadata:
        // binary di-probe aman dan hasil probe menang atas klaim
        // metadata (termasuk klaim legacy padahal >=0.9). Klaim
        // >=0.9 yang gagal probe menolak rollback.
        return probe_claimed_version(bak, &v, dir, port_num)
            .map_err(|e| format!(
                "metadata backup menyebut v{} tapi {}; \
                 rollback ditolak, tidak ada yang diganti", v, e));
    }
    match read_version_file(&version_bak_path(exe))? {
        Some(v) => {
            probe_claimed_version(bak, &v, dir, port_num)
                .map_err(|e| format!(
                    "VERSION.bak v{} tapi {}; \
                     rollback ditolak, tidak ada yang diganti", v, e))
        }
        None => match probe_binary_version(bak, dir, port_num)? {
            Some(v) => Ok(v),
            None => Err(
                "metadata backup dan VERSION.bak tidak ada dan arsitektur \
                 binary backup beda host sehingga tidak bisa di-probe; \
                 versi backup tidak ditebak, rollback ditolak".into()),
        },
    }
}
/// Tukar isi exe <-> bak lewat stage copy unik + rename fsync.
fn swap_exe_bak(exe: &Path, bak: &Path) -> Result<(), String> {
    validate_executable_elf_file(bak).map_err(|e| format!(
        "binary backup {} bukan ELF utuh host ini ({}); rollback \
         ditolak, tidak ada yang diganti", bak.display(), e))?;
    let dir = exe.parent()
        .ok_or_else(|| format!("exe tanpa direktori: {}", exe.display()))?;
    let bak_tmp = stage_copy(bak, dir, "nekorouter-rollback", 0o755)?;
    let exe_tmp = match stage_copy(exe, dir, "nekorouter-rolled", 0o755) {
        Ok(t) => t,
        Err(e) => { let _ = std::fs::remove_file(&bak_tmp); return Err(e); }
    };
    if let Err(e) = rename_fsync(&bak_tmp, exe) {
        let _ = std::fs::remove_file(&bak_tmp);
        let _ = std::fs::remove_file(&exe_tmp);
        return Err(e);
    }
    // Exe sudah isi backup; bak wajib jadi isi exe lama. Gagal di sini
    // dilaporkan apa adanya (exe tetap versi backup, tmp berisi versi
    // lama disebut supaya bisa dipulihkan manual).
    rename_fsync(&exe_tmp, bak).map_err(|e| format!(
        "{}; exe sudah versi backup, binary versi lama ada di {}",
        e, exe_tmp.display()))
}
fn write_rollback_files(exe: &Path, version: &str, bak_version: &str, dir: &str) {
    if let Err(e) = write_version_file(exe, version) {
        eprintln!("{} tulis VERSION v{} gagal: {}", warn("PERINGATAN:"), version, clean(&e));
    }
    match atomic_write_file(&version_bak_path(exe),
                            format!("{}\n", bak_version).as_bytes(), 0o644) {
        Ok(()) => {}
        Err(e) => eprintln!("{} tulis VERSION.bak v{} gagal: {}",
                            warn("PERINGATAN:"), bak_version, clean(&e)),
    }
    if let Err(e) = write_update_backup_metadata(dir, bak_version, exe, &bak_path(exe)) {
        eprintln!("{} tulis metadata backup gagal: {}. VERSION.bak tetap jadi acuan rollback.",
                  warn("PERINGATAN:"), clean(&e));
    }
}
fn rollback_cmd() -> i32 {
    let lock = match acquire_operation_lock("rollback") {
        Ok(l) => l,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let dir = data_dir();
    let state = match target_state() {
        Ok(s) => s,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let (exe, running) = match &state {
        TargetState::Running(t) => (PathBuf::from(&t.exe), Some(t.clone())),
        TargetState::NoServer { stale } => {
            let current = match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => { eprintln!("{} current_exe tidak diketahui: {}", bad("GAGAL:"), e); return 1; }
            };
            match offline_target_exe(stale.as_ref(), &current) {
                Ok(e) => (e, None),
                Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
            }
        }
    };
    let exe = match validate_executable_file(&exe) {
        Ok(e) => e,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let bak = bak_path(&exe);
    match std::fs::symlink_metadata(&bak) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            eprintln!("{} {} bukan file reguler (symlink ditolak); rollback dibatalkan.",
                      bad("GAGAL:"), clean(&bak.display().to_string()));
            return 1;
        }
        Err(_) => {
            eprintln!("{} tidak ada binary backup {} untuk rollback. \
                       Backup dibuat saat update/install mengganti binary.",
                      bad("GAGAL:"), clean(&bak.display().to_string()));
            return 1;
        }
    }
    if let Err(e) = validate_executable_file(&bak) {
        eprintln!("{} binary backup tidak valid: {}", bad("GAGAL:"), clean(&e));
        return 1;
    }
    let expected = match resolve_rollback_expected(&exe, &bak, &dir, port()) {
        Ok(v) => v,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    // Versi isi exe disk wajib terbukti sebelum tukar.
    let exe_hash = match sha256_file(&exe) {
        Ok(h) => h,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let bak_hash = match sha256_file(&bak) {
        Ok(h) => h,
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let running_version: Option<String> = running.as_ref().and_then(|t| {
        if t.legacy {
            plain_health(t.port).and_then(|h| legacy_health_version(&h, None).ok())
        } else { t.version.clone() }
    });
    let disk_version = match read_version_file(&version_path(&exe)) {
        Ok(Some(v)) => {
            // VERSION tidak dipercaya mentah: hash image berjalan
            // menang, selain itu probe isi exe dan hasil probe
            // menang atas file yang basi/berbohong. Klaim >=0.9
            // yang gagal probe = versi disk tidak terbukti.
            if process_image_sha256(None).as_deref() == Some(exe_hash.as_str()) {
                Some(VERSION.to_string())
            } else if running.as_ref().map(|t| {
                process_image_sha256(Some(t.pid)).as_deref() == Some(exe_hash.as_str())
            }).unwrap_or(false) {
                running_version.clone()
            } else {
                match probe_claimed_version(&exe, &v, &dir, port()) {
                    Ok(probed) => Some(probed),
                    Err(e) => {
                        eprintln!("{} VERSION v{} di samping exe tidak terbukti: {}; rollback ditolak supaya VERSION.bak tidak mengarang.",
                                  bad("GAGAL:"), v, clean(&e));
                        return 1;
                    }
                }
            }
        }
        Ok(None) => {
            if process_image_sha256(None).as_deref() == Some(exe_hash.as_str()) {
                Some(VERSION.to_string())
            } else if running.as_ref().map(|t| {
                process_image_sha256(Some(t.pid)).as_deref() == Some(exe_hash.as_str())
            }).unwrap_or(false) {
                running_version.clone()
            } else {
                match probe_binary_version(&exe, &dir, port()) {
                    Ok(v) => v,
                    Err(_) => None,
                }
            }
        }
        Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); return 1; }
    };
    let Some(disk_version) = disk_version else {
        eprintln!("{} versi binary disk {} tidak bisa dibuktikan (VERSION tidak ada \
                   dan probe gagal); rollback ditolak supaya VERSION.bak tidak mengarang. \
                   Tulis versi sebenarnya ke VERSION di samping exe bila yakin, lalu coba lagi.",
                  bad("GAGAL:"), clean(&exe.display().to_string()));
        return 1;
    };
    // Disk sudah isi backup.
    if exe_hash == bak_hash {
        write_rollback_files(&exe, &expected, &expected, &dir);
        match &running {
            None => {
                println!("{} binary disk sudah versi backup (v{}); tidak ada yang diganti.",
                         ok("OK"), expected);
                println!("Jalankan: termux-wake-lock && ./nekorouter");
                return 0;
            }
            Some(_) if running_version.as_deref() == Some(expected.as_str()) => {
                println!("{} binary dan proses sudah versi backup (v{}); \
                          tidak ada yang diganti dan server tidak restart.",
                         ok("OK"), expected);
                return 0;
            }
            Some(t) => {
                println!("Binary di disk sudah v{}, proses masih v{}. Restart saja...",
                         expected, running_version.as_deref().unwrap_or("?"));
                if let Err(e) = stop_locked(&dir, port(), Some(lock.token())) {
                    eprintln!("{} {}", bad("GAGAL:"), clean(&e));
                    return 1;
                }
                let _ = t;
                return match start_background_verified(&exe, Some(&expected)) {
                    Ok(pid) => {
                        println!("{} rollback selesai, server jalan v{} (PID {}).",
                                 ok("OK"), expected, pid);
                        0
                    }
                    Err(e) => { eprintln!("{} {}", bad("GAGAL:"), clean(&e)); 1 }
                };
            }
        }
    }
    println!("Rollback v{} -> v{} (binary sekarang disimpan jadi backup, \
              rollback lagi untuk kembali)...", disk_version, expected);
    if running.is_some() {
        if let Err(e) = stop_locked(&dir, port(), Some(lock.token())) {
            eprintln!("{} {} Rollback dibatalkan, binary tidak diganti.",
                      bad("GAGAL:"), clean(&e));
            return 1;
        }
    }
    if let Err(e) = swap_exe_bak(&exe, &bak) {
        eprintln!("{} tukar binary rollback gagal: {}", bad("GAGAL:"), clean(&e));
        if running.is_some() {
            match start_background_verified(&exe, Some(&disk_version)) {
                Ok(pid) => eprintln!("Server versi semula jalan lagi (PID {}).", pid),
                Err(e2) => eprintln!("{} start pemulihan gagal: {}",
                                     bad("GAGAL:"), clean(&e2)),
            }
        }
        return 1;
    }
    write_rollback_files(&exe, &expected, &disk_version, &dir);
    if running.is_none() {
        println!("{} rollback terpasang v{} di {} (backup sekarang v{}).",
                 ok("OK"), expected, clean(&exe.display().to_string()), disk_version);
        println!("Jalankan: termux-wake-lock && ./nekorouter");
        return 0;
    }
    match start_background_verified(&exe, Some(&expected)) {
        Ok(pid) => {
            println!("{} rollback selesai, server jalan v{} (PID {}).",
                     ok("OK"), expected, pid);
            0
        }
        Err(e) => {
            eprintln!("{} server versi backup gagal verifikasi: {}. Tukar balik...",
                      bad("GAGAL:"), clean(&e));
            if let Err(e2) = swap_exe_bak(&exe, &bak) {
                eprintln!("{} tukar balik gagal: {}. Manual: cp {} {}",
                          bad("GAGAL:"), clean(&e2),
                          clean(&bak.display().to_string()),
                          clean(&exe.display().to_string()));
                return 1;
            }
            write_rollback_files(&exe, &disk_version, &expected, &dir);
            match start_background_verified(&exe, Some(&disk_version)) {
                Ok(pid) => eprintln!(
                    "Versi semula v{} jalan lagi (PID {}); rollback tidak jadi.",
                    disk_version, pid),
                Err(e2) => eprintln!("{} start versi semula gagal: {}",
                                     bad("GAGAL:"), clean(&e2)),
            }
            1
        }
    }
}

// ---------- supervisor update/rollback dashboard ----------
// Hidden: __supervise-update old_pid=N old_start=S exe=PATH bak=PATH
//   expected_version=X.Y.Z data_dir=PATH port=N lock_token=T mode=update|rollback
// exe sudah berisi binary tujuan, bak berisi binary sebelumnya. Supervisor
// takeover lock, tunggu proses lama mati + port bebas, start exe versi
// expected terverifikasi 3 detik; gagal -> restore bak ke exe + VERSION
// bak, start lama dan verifikasi. Hasil ke DATA_DIR/update-result.json.
struct SuperviseArgs {
    old_pid: u32, old_start: String, exe: PathBuf, bak: PathBuf,
    expected_version: String, data_dir: String, port: u16,
    lock_token: String, mode: String,
    /// Versi isi bak sebenarnya menurut pengirim (metadata hash cocok
    /// atau probe terisolasi di sisi pengirim). Opsional untuk
    /// kompatibilitas pengirim lama.
    old_version: Option<String>,
}
/// Cross-check old_version supervisor dengan VERSION.bak yang dibaca:
/// keduanya ada tapi beda = Err (gagal sebelum ready/start, tidak
/// membunuh apa pun). VERSION.bak tidak ada: old_version boleh jadi
/// expected rollback. Tanpa old_version: pakai VERSION.bak.
fn supervisor_rollback_expected(old_version: Option<&str>,
                                version_bak: Option<&str>)
    -> Result<Option<String>, String> {
    match (old_version, version_bak) {
        (Some(old), Some(bak)) if old != bak => Err(format!(
            "old_version supervisor v{} tidak cocok VERSION.bak v{}; \
             dibatalkan sebelum ready/start, tidak ada yang dibunuh",
            old, bak)),
        (Some(old), _) => Ok(Some(old.to_string())),
        (None, bak) => Ok(bak.map(|v| v.to_string())),
    }
}
fn parse_supervise_args(args: &[String]) -> Result<SuperviseArgs, String> {
    let mut map: std::collections::HashMap<String, String> = Default::default();
    for a in args {
        let (k, v_hex) = a.split_once('=')
            .ok_or_else(|| format!("argumen supervisor bukan key=value: {:?}", clean(a)))?;
        // Nilai hex-encoded UTF-8 (main meng-encode supaya path berisi
        // spasi/equals aman). Hex tidak valid = tolak.
        if v_hex.is_empty() || v_hex.len() % 2 != 0
            || !v_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("nilai supervisor {} bukan hex valid", clean(k)));
        }
        let bytes: Vec<u8> = (0..v_hex.len()).step_by(2)
            .map(|i| u8::from_str_radix(&v_hex[i..i + 2], 16).unwrap_or(0)).collect();
        let v = String::from_utf8(bytes)
            .map_err(|_| format!("nilai supervisor {} bukan UTF-8", clean(k)))?;
        if v.is_empty() || v.chars().any(|c| c.is_control() || is_bidi_control(c)) {
            return Err(format!("nilai supervisor {} tidak valid", clean(k)));
        }
        if map.insert(k.to_string(), v).is_some() {
            return Err(format!("argumen supervisor duplikat: {}", clean(k)));
        }
    }
    let allowed = ["old_pid", "old_start", "exe", "bak", "expected_version",
                   "data_dir", "port", "lock_token", "mode", "old_version"];
    for k in map.keys() {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("argumen supervisor tidak dikenal: {}", clean(k)));
        }
    }
    let get = |k: &str| map.get(k).cloned()
        .ok_or_else(|| format!("argumen supervisor {} hilang", k));
    let old_pid: u32 = parse_u32_exact(&get("old_pid")?)
        .ok_or_else(|| "old_pid tidak valid".to_string())?;
    if old_pid == 0 || old_pid == std::process::id() {
        return Err("old_pid tidak valid".into());
    }
    let old_start = get("old_start")?;
    if old_start.is_empty() || !old_start.bytes().all(|b| b.is_ascii_digit()) {
        return Err("old_start tidak valid".into());
    }
    let exe = PathBuf::from(get("exe")?);
    let bak = PathBuf::from(get("bak")?);
    if !exe.is_absolute() || !bak.is_absolute() {
        return Err("exe/bak supervisor harus path absolut".into());
    }
    if exe.parent() != bak.parent() {
        return Err("exe/bak supervisor harus satu direktori".into());
    }
    let expected_version = get("expected_version")?;
    if parse_semver_exact(&expected_version).is_none() {
        return Err("expected_version bukan semver persis".into());
    }
    let data_dir_arg = get("data_dir")?;
    let port_arg: u16 = parse_u32_exact(&get("port")?)
        .filter(|n| (1..=65535).contains(n))
        .ok_or_else(|| "port tidak valid".to_string())? as u16;
    let lock_token = get("lock_token")?;
    if lock_token.len() < 16 || lock_token.len() > 128
        || !lock_token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("lock_token tidak valid".into());
    }
    let mode = get("mode")?;
    if mode != "update" && mode != "rollback" {
        return Err("mode harus update|rollback".into());
    }
    let old_version = map.get("old_version").cloned();
    if let Some(v) = &old_version {
        if parse_semver_exact(v).is_none() {
            return Err("old_version bukan semver persis".into());
        }
    }
    Ok(SuperviseArgs { old_pid, old_start, exe, bak, expected_version,
                       data_dir: data_dir_arg, port: port_arg, lock_token,
                       mode, old_version })
}
fn write_update_result(dir: &str, v: &Value) {
    let body = v.to_string() + "\n";
    if let Err(e) = atomic_write_file(&Path::new(dir).join("update-result.json"),
                                      body.as_bytes(), 0o600) {
        eprintln!("[supervisor] tulis update-result.json: {}", clean(&e));
    }
}
fn supervise_update_cmd(args: &[String]) -> i32 {
    let a = match parse_supervise_args(args) {
        Ok(a) => a,
        Err(e) => { eprintln!("[supervisor] {}", clean(&e)); return 2; }
    };
    // Argumen harus cocok env terpilih; kalau tidak, jangan sentuh apa pun.
    let env_data = canonical_data_dir().unwrap_or_default();
    let arg_data = canonical_string(Path::new(&a.data_dir)).unwrap_or_default();
    if a.port != port() || arg_data.is_empty() || arg_data != env_data {
        eprintln!("[supervisor] data_dir/port argumen tidak cocok env; dibatalkan");
        return 2;
    }
    let dir = data_dir();
    let result = |ok: bool, pid: Option<u32>, version: Option<&str>, error: Option<&str>| {
        write_update_result(&dir, &json!({
            "ok": ok, "mode": a.mode, "expected_version": a.expected_version,
            "version": version, "pid": pid, "error": error, "ts": now_secs(),
        }));
    };
    let _lock = match takeover_operation_lock(&dir, &a.lock_token,
                                              &format!("supervise-{}", a.mode)) {
        Ok(l) => l,
        Err(e) => {
            result(false, None, None, Some(&e));
            eprintln!("[supervisor] {}", clean(&e));
            return 1;
        }
    };
    // Validasi file sebelum handshake: bila bak/exe/VERSION.bak tidak
    // beres, keluar tanpa ready supaya proses lama memulihkan file dan
    // tetap jalan. VERSION.bak dibaca/divalidasi di sini, sebelum
    // rename/start apa pun, bukan sesudah exe terganti.
    for (label, path) in [("exe", &a.exe), ("bak", &a.bak)] {
        let valid = std::fs::symlink_metadata(path)
            .map(|m| m.is_file()).unwrap_or(false)
            && validate_executable_file(path).is_ok();
        if !valid {
            let e = format!("{} supervisor {} bukan file reguler executable",
                            label, path.display());
            result(false, None, None, Some(&e));
            eprintln!("[supervisor] {}", clean(&e));
            return 1;
        }
    }
    let version_bak = match read_version_file(&version_bak_path(&a.exe)) {
        Ok(v) => v,
        Err(e) => {
            result(false, None, None, Some(&e));
            eprintln!("[supervisor] VERSION.bak tidak valid: {}", clean(&e));
            return 1;
        }
    };
    // old_version wajib cocok VERSION.bak yang dibaca; mismatch gagal
    // di sini, sebelum ready/start, tanpa membunuh apa pun. Bila
    // VERSION.bak tidak ada, old_version jadi expected rollback.
    if let Err(e) = supervisor_rollback_expected(
        a.old_version.as_deref(), version_bak.as_deref()) {
        result(false, None, None, Some(&e));
        eprintln!("[supervisor] {}", clean(&e));
        return 1;
    }
    // Ready/result aman: ready 0600 atomik berisi token persis (token di
    // argv supervisor memang masih perlu untuk takeover lock), result
    // tidak pernah memuat token. Ready dibersihkan di akhir bila milik kita.
    // Handshake ke proses lama: ready berisi token persis. Proses lama
    // baru keluar sesudah melihat ini, jadi tulis SEBELUM wait_gone.
    let ready_path = Path::new(&dir).join("update-supervisor.ready");
    if let Err(e) = atomic_write_file(&ready_path,
                                      format!("{}\n", a.lock_token).as_bytes(), 0o600) {
        result(false, None, None, Some(&e));
        eprintln!("[supervisor] tulis ready: {}", clean(&e));
        return 1;
    }
    let code = supervise_after_takeover(&a, &dir, &result);
    // Bersihkan ready milik kita supaya tidak basi untuk operasi berikut.
    if std::fs::read_to_string(&ready_path)
        .map(|c| c.trim() == a.lock_token).unwrap_or(false) {
        let _ = std::fs::remove_file(&ready_path);
        fsync_dir(Path::new(&dir));
    }
    code
}
fn running_version_in(dir: &str, port_num: u16) -> Option<String> {
    match target_state_in(dir, port_num) {
        Ok(TargetState::Running(t)) if t.legacy => plain_health(port_num)
            .and_then(|h| legacy_health_version(&h, None).ok()),
        Ok(TargetState::Running(t)) => t.version,
        _ => None,
    }
}
fn supervise_after_takeover(a: &SuperviseArgs, dir: &str,
                            result: &dyn Fn(bool, Option<u32>, Option<&str>, Option<&str>))
    -> i32 {
    // Tunggu proses lama (pid+start persis) mati dan port bebas. Tidak
    // membunuh apa pun: PID reuse = proses lama sudah mati.
    if !wait_gone(a.old_pid, &a.old_start, a.port, 30) {
        let e = "proses lama tidak mati/port tidak bebas dalam 30 detik; \
                 supervisor tidak membunuh apa pun";
        result(false, None, None, Some(e));
        eprintln!("[supervisor] {}", e);
        return 1;
    }
    // Jalur utama: probe exe tujuan bila >= 0.9 (probe selalu
    // terisolasi temp/env_clear/port bebas, jadi exe legacy yang
    // menyamar >= 0.9 hanya serve di temp dan gagal bersih), tulis
    // VERSION tujuan, baru start. Kegagalan probe/tulis VERSION
    // sebelum start = gagal dan rollback, bukan start membabi buta.
    let primary: Result<u32, String> = (|| {
        if !is_legacy_version(&a.expected_version) {
            probe_binary_version_expected(&a.exe, &a.expected_version, dir, a.port)?;
        }
        write_version_file(&a.exe, &a.expected_version)
            .map_err(|e| format!("tulis VERSION sebelum start gagal: {}", e))?;
        start_background_verified_in(&a.exe, Some(&a.expected_version), dir, a.port)
    })();
    match primary {
        Ok(pid) => {
            result(true, Some(pid), Some(&a.expected_version), None);
            println!("[supervisor] {} selesai, server v{} pid {}",
                     a.mode, a.expected_version, pid);
            0
        }
        Err(e) => {
            eprintln!("[supervisor] start v{} gagal: {}. Rollback ke backup...",
                      a.expected_version, clean(&e));
            // Expected rollback: old_version yang sudah cross-check
            // VERSION.bak sebelum ready dipakai langsung tanpa probe
            // (termasuk bila VERSION.bak tidak ada). Tanpa old_version,
            // VERSION.bak divalidasi sebelum rename dan binary bak
            // di-probe terisolasi bila >= 0.9, legacy lewat health.
            let (expected, expected_err) = match &a.old_version {
                Some(old) => {
                    match read_version_file(&version_bak_path(&a.exe)) {
                        Ok(vb) => match supervisor_rollback_expected(
                            Some(old), vb.as_deref()) {
                            Ok(v) => (v, None),
                            Err(e2) => (Some(old.clone()), Some(e2)),
                        },
                        Err(e2) => (Some(old.clone()), Some(e2)),
                    }
                }
                None => match rollback_expected_version(
                    &a.exe, &a.bak, dir, a.port) {
                    Ok(v) => (v, None),
                    Err(e2) => (None, Some(e2)),
                },
            };
            if let Some(e2) = &expected_err {
                eprintln!("[supervisor] VERSION.bak tidak valid: {}; rollback tetap dicoba",
                          clean(e2));
            }
            // Rollback file gagal pun start pemulihan tetap dicoba: exe
            // mungkin sudah terganti dan server harus hidup lagi.
            let rollback_file_err = rollback_exe_files(
                &a.exe, &a.bak, expected.as_deref()).err();
            if let Some(e2) = &rollback_file_err {
                eprintln!("[supervisor] restore backup gagal: {}; start tetap dicoba",
                          clean(e2));
            }
            let mode = match expected.as_deref() {
                Some(v) if is_legacy_version(v) => StartMode::Legacy,
                Some(_) => StartMode::New,
                None => StartMode::Auto,
            };
            match start_background_verified_mode_in(
                &a.exe, expected.as_deref(), mode, dir, a.port) {
                Ok(pid) => {
                    let version = running_version_in(dir, a.port)
                        .or_else(|| expected.clone());
                    result(false, Some(pid), version.as_deref(),
                           Some(&format!("{} gagal, rollback berhasil: {}", a.mode, e)));
                    eprintln!("[supervisor] rollback berhasil, server lama pid {}", pid);
                    1
                }
                Err(e2) => {
                    result(false, None, None, Some(&format!(
                        "{} gagal ({}), rollback start gagal ({}){}",
                        a.mode, e, e2,
                        rollback_file_err.as_deref()
                            .map(|x| format!(", restore backup gagal ({})", x))
                            .unwrap_or_default())));
                    eprintln!("[supervisor] rollback start gagal: {}", clean(&e2));
                    1
                }
            }
        }
    }
}

#[cfg(test)]
mod cli_tests {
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
    fn help_memuat_semua_perintah() {
        let h = help_text();
        for c in ["status", "stop", "restart", "log", "update", "doctor", "help"] {
            assert!(h.contains(c), "help tanpa {}", c);
        }
    }
    #[test]
    fn env_validation_ketat() {
        assert!(validate_env_values(Some("20128"), Some("/data/x"), Some("sk-abcdefghijklmnop")).is_ok());
        assert!(validate_env_values(None, Some("/data/x"), None).is_ok());
        for bad_port in ["", "0", "65536", " 20128", "20128 ", "+20128", "20x28", "20128\n", "020128", "00"] {
            assert!(validate_env_values(Some(bad_port), Some("/d"), None).is_err(),
                    "PORT {:?} harus ditolak", bad_port);
        }
        assert!(validate_env_values(None, Some(""), None).is_err());
        assert!(validate_env_values(None, Some("/d\nx"), None).is_err());
        assert!(validate_env_values(None, Some("/d"), Some("")).is_err());
        assert!(validate_env_values(None, Some("/d"), Some(" sk")).is_err());
        assert!(validate_env_values(None, Some("/d"), Some("sk ")).is_err());
        assert!(validate_env_values(None, Some("/d"), Some("sk\r\nx")).is_err());
        assert!(validate_env_values(None, Some("/d"), Some(&"k".repeat(513))).is_err());
        assert!(validate_env_values(None, Some("/d"), Some(&"k".repeat(512))).is_ok());
    }
    #[test]
    fn pidfile_baru_dan_lama() {
        let new = parse_pidfile_text(
            r#"{"pid":123,"port":20128,"data_dir":"/data/x","exe":"/home/u/nekorouter","start_time":"98765","version":"0.9.0"}"#)
            .unwrap();
        assert!(!new.legacy && new.pid == 123 && new.version.as_deref() == Some("0.9.0"));
        let old = parse_pidfile_text("456 20128\n").unwrap();
        assert!(old.legacy && old.pid == 456 && old.port == 20128);
        // Tolak: field ekstra, versi bukan semver, format campur, multi-baris.
        assert!(parse_pidfile_text(
            r#"{"pid":1,"port":2,"data_dir":"/d","exe":"/e","start_time":"3","version":"0.9.0","x":1}"#).is_err());
        assert!(parse_pidfile_text(
            r#"{"pid":1,"port":2,"data_dir":"/d","exe":"/e","start_time":"3","version":"v0.9"}"#).is_err());
        assert!(parse_pidfile_text("123").is_err());
        assert!(parse_pidfile_text("123 20128 ekstra").is_err());
        assert!(parse_pidfile_text("123 20128\n456 20128").is_err());
        assert!(parse_pidfile_text("0 20128").is_err());
    }
    #[test]
    fn pidfile_env_mismatch_terdeteksi() {
        let pf = parse_pidfile_text(
            r#"{"pid":1,"port":20128,"data_dir":"/data/x","exe":"/e","start_time":"3","version":"0.9.0"}"#).unwrap();
        assert!(pidfile_env_mismatch(&pf, 20128, "/data/x").is_none());
        assert!(pidfile_env_mismatch(&pf, 20129, "/data/x").is_some());
        assert!(pidfile_env_mismatch(&pf, 20128, "/data/y").is_some());
    }
    #[test]
    fn argv_persis_saja() {
        assert!(argv_shape_ok(&["/x/nekorouter".into()]));
        assert!(argv_shape_ok(&["/x/nekorouter".into(), "serve".into()]));
        assert!(!argv_shape_ok(&["/x/nekorouter".into(), "start".into()]));
        assert!(!argv_shape_ok(&["/x/nekorouter".into(), "serve".into(), "x".into()]));
        assert!(!argv_shape_ok(&["/x/nekorouter".into(), "".into()]));
        assert!(argv0_matches("nekorouter", "/home/u/nekorouter", 1));
        assert!(!argv0_matches("bukan-nekorouter", "/home/u/nekorouter", 1));
        assert!(!argv0_matches("", "/home/u/nekorouter", 1));
    }
    #[test]
    fn proc_stat_start_time_field22() {
        // comm mengandung spasi dan kurung: parse dari ") " terakhir.
        let stat = "123 (nekorouter (x)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 424242 20";
        let (state, start) = parse_proc_stat(stat).unwrap();
        assert_eq!(state, 'S');
        assert_eq!(start, "424242");
        assert!(parse_proc_stat("123 (x) S 1 2").is_none());
    }
    #[test]
    fn log_args_persis() {
        assert_eq!(parse_log_args(&[]).unwrap(), (50, false));
        assert_eq!(parse_log_args(&["10".into()]).unwrap(), (10, false));
        assert_eq!(parse_log_args(&["-f".into()]).unwrap(), (50, true));
        assert_eq!(parse_log_args(&["10".into(), "-f".into()]).unwrap(), (10, true));
        assert_eq!(parse_log_args(&["-f".into(), "10".into()]).unwrap(), (10, true));
        for bad in [vec!["0"], vec!["1001"], vec!["-1"], vec!["abc"], vec!["--follow"],
                    vec!["10", "20"], vec!["-f", "-f"], vec!["10", "-f", "x"], vec!["+5"], vec!["050"]] {
            let args: Vec<String> = bad.iter().map(|s| s.to_string()).collect();
            assert!(parse_log_args(&args).is_err(), "{:?} harus ditolak", bad);
        }
    }
    #[test]
    fn semver_dan_downgrade() {
        assert_eq!(parse_semver_exact("0.9.0"), Some((0, 9, 0)));
        for bad in ["v0.9.0", "0.9", "0.09.0", "0.9.0-beta", "0.9.0 ", ""] {
            assert_eq!(parse_semver_exact(bad), None, "{:?}", bad);
        }
        let floors = vec![("CLI".to_string(), (0, 9, 0)),
                          ("server".to_string(), (0, 10, 0))];
        assert!(downgrade_rejected((0, 9, 5), &floors).is_some());
        assert!(downgrade_rejected((0, 10, 0), &floors).is_none());
        assert!(downgrade_rejected((1, 0, 0), &floors).is_none());
        assert!(parse_semver_exact("0.9.0") > parse_semver_exact("0.8.9"));
        assert!(is_legacy_version("0.8.9") && is_legacy_version("0.6.0"));
        assert!(!is_legacy_version("0.9.0") && !is_legacy_version("v0.6.0"));
    }
    #[test]
    fn trio_wajib_dua_hash_cocok() {
        let version = b"0.9.0\n";
        let mut binary = vec![0u8; 1024 * 1024];
        binary[..4].copy_from_slice(b"\x7fELF");
        binary[4] = 2; // ELF64
        binary[5] = 1; // little-endian
        binary[6] = 1;
        binary[16..18].copy_from_slice(&3u16.to_le_bytes());
        binary[18..20].copy_from_slice(&183u16.to_le_bytes()); // AArch64
        binary[20..24].copy_from_slice(&1u32.to_le_bytes());
        binary[24..32].copy_from_slice(&256u64.to_le_bytes());
        binary[32..40].copy_from_slice(&64u64.to_le_bytes());
        binary[52..54].copy_from_slice(&64u16.to_le_bytes());
        binary[54..56].copy_from_slice(&56u16.to_le_bytes());
        binary[56..58].copy_from_slice(&1u16.to_le_bytes());
        binary[58..60].copy_from_slice(&64u16.to_le_bytes());
        binary[64..68].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        binary[68..72].copy_from_slice(&5u32.to_le_bytes()); // R+X
        binary[64 + 32..64 + 40]
            .copy_from_slice(&((1024 * 1024) as u64).to_le_bytes());
        binary[64 + 40..64 + 48]
            .copy_from_slice(&((1024 * 1024) as u64).to_le_bytes());
        let sums = format!("{}  nekorouter-arm64\n{}  VERSION\n",
                           hex_bytes(&sha256(&binary)), hex_bytes(&sha256(version)));
        let dl = verify_trio(version, &sums, binary.clone()).unwrap();
        assert_eq!(dl.version, "0.9.0");
        // Sums tanpa VERSION ditolak, hash campur ditolak, VERSION invalid ditolak.
        let only_bin = format!("{}  nekorouter-arm64\n", hex_bytes(&sha256(&binary)));
        assert!(verify_trio(version, &only_bin, binary.clone()).is_err());
        let mixed = format!("{}  nekorouter-arm64\n{}  VERSION\n",
                            hex_bytes(&sha256(&binary)), hex_bytes(&sha256(b"0.8.0\n")));
        assert!(verify_trio(version, &mixed, binary.clone()).is_err());
        assert!(verify_trio(b"bukan-versi\n", &sums, binary.clone()).is_err());
        // ELF bukan 64-bit LE AArch64 ditolak walau hash trio cocok:
        // 32-bit, big-endian, dan e_machine x86_64.
        for (class, data, machine) in [(1u8, 1u8, 183u16),
                                       (2, 2, 183),
                                       (2, 1, 62)] {
            let mut wrong = binary.clone();
            wrong[4] = class;
            wrong[5] = data;
            wrong[18..20].copy_from_slice(&machine.to_le_bytes());
            let sums_wrong = format!(
                "{}  nekorouter-arm64\n{}  VERSION\n",
                hex_bytes(&sha256(&wrong)), hex_bytes(&sha256(version)));
            assert!(verify_trio(version, &sums_wrong, wrong).is_err(),
                    "class {} data {} machine {} harus ditolak",
                    class, data, machine);
        }
        assert!(is_elf64_le_aarch64(&binary));
    }
    #[test]
    fn health_proof_mengikat_identitas() {
        let target = Target {
            pid: 123, port: 20128, data_dir: "/data/x".into(),
            exe: "/home/u/nekorouter".into(), start_time: "98765".into(),
            version: Some("0.9.0".into()), legacy: false,
        };
        let challenge = "a".repeat(64);
        let proof = health_proof("kunci-uji", &challenge, 123, "0.9.0",
                                 20128, "/data/x", "98765");
        let good = json!({"ok":true,"pid":123,"port":20128,"version":"0.9.0",
                          "data_dir":"/data/x","start_time":"98765","proof":proof});
        assert!(verify_health_identity(&target, &good, &challenge, "kunci-uji").is_ok());
        // Key salah, pid beda, data beda: semua ditolak.
        assert!(verify_health_identity(&target, &good, &challenge, "kunci-lain").is_err());
        let mut bad_pid = good.clone(); bad_pid["pid"] = json!(124);
        assert!(verify_health_identity(&target, &bad_pid, &challenge, "kunci-uji").is_err());
        let mut bad_data = good.clone(); bad_data["data_dir"] = json!("/data/y");
        assert!(verify_health_identity(&target, &bad_data, &challenge, "kunci-uji").is_err());
        let mut no_proof = good.clone(); no_proof.as_object_mut().unwrap().remove("proof");
        assert!(verify_health_identity(&target, &no_proof, &challenge, "kunci-uji").is_err());
    }
    #[test]
    fn lock_decision_stale_dan_held() {
        let owner = LockOwner { pid: 10, start_time: "111".into(), exe: "/bin/x".into(),
                                op: "update".into(), created: 0, token: "t".repeat(32) };
        let alive = ('S', "111".to_string(), "/bin/x".to_string());
        assert_eq!(lock_decision(Some(&owner), Some(&alive), 0), LockDecision::Held);
        // PID reuse: start beda = stale. Mati: proc None = stale.
        let reused = ('S', "222".to_string(), "/bin/x".to_string());
        assert_eq!(lock_decision(Some(&owner), Some(&reused), 0), LockDecision::Stale);
        assert_eq!(lock_decision(Some(&owner), None, 0), LockDecision::Stale);
        let zombie = ('Z', "111".to_string(), "/bin/x".to_string());
        assert_eq!(lock_decision(Some(&owner), Some(&zombie), 0), LockDecision::Stale);
        // Owner tak terbaca: muda ditahan, tua boleh direbut.
        assert_eq!(lock_decision(None, None, 5), LockDecision::UnreadableYoung);
        assert_eq!(lock_decision(None, None, 60), LockDecision::UnreadableOld);
    }
    #[test]
    fn lock_acquire_stale_reclaim_dan_token_drop() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-lock-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        // Acquire normal; acquire kedua selagi owner hidup ditolak.
        let lock = acquire_operation_lock_in(&dir_s, "update", 10).unwrap();
        assert!(acquire_operation_lock_in(&dir_s, "stop", 10).is_err());
        // Token berubah (takeover): drop pemilik lama tidak mencabut lock.
        let lock_dir = lock_dir_in(&dir_s);
        let mut owner = read_lock_owner(&lock_dir).unwrap();
        let token = owner.token.clone();
        owner.pid = 999_999; // pura-pura supervisor lain
        write_lock_owner(&lock_dir, &owner).unwrap();
        drop(lock);
        assert!(lock_dir.exists(), "drop token/pid beda tidak boleh hapus lock");
        // Owner mati (pid tidak ada) = stale, direbut sesudah grace singkat.
        let lock2 = acquire_operation_lock_in(&dir_s, "stop", 10).unwrap();
        assert_ne!(lock2.token(), token);
        drop(lock2);
        assert!(!lock_dir.exists(), "drop owner sendiri menghapus lock");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn supervise_args_ketat() {
        let enc = |k: &str, v: &str| format!("{}={}", k, hex_bytes(v.as_bytes()));
        let good: Vec<String> = vec![
            enc("old_pid", "123"), enc("old_start", "98765"),
            enc("exe", "/home/u/nekorouter"),
            enc("bak", "/home/u/nekorouter.bak"),
            enc("expected_version", "0.9.0"), enc("data_dir", "/data/x"),
            enc("port", "20128"),
            enc("lock_token", "abcdef0123456789abcdef0123456789"),
            enc("mode", "update"),
        ];
        assert!(parse_supervise_args(&good).is_ok());
        let mut bad = good.clone(); bad.push(enc("mode", "rollback"));
        assert!(parse_supervise_args(&bad).is_err()); // duplikat
        let mut bad2 = good.clone(); bad2[8] = enc("mode", "hapus");
        assert!(parse_supervise_args(&bad2).is_err());
        let mut bad3 = good.clone(); bad3.remove(0);
        assert!(parse_supervise_args(&bad3).is_err()); // hilang
        let mut bad4 = good.clone(); bad4.push(enc("jahat", "1"));
        assert!(parse_supervise_args(&bad4).is_err()); // tak dikenal
        let mut bad5 = good.clone(); bad5[0] = "old_pid=123".into();
        // "123" hex ganjil -> tolak; nilai polos tidak diterima.
        assert!(parse_supervise_args(&bad5).is_err());
        // old_version opsional, semver persis saja.
        let mut with_old = good.clone();
        with_old.push(enc("old_version", "0.6.0"));
        assert_eq!(parse_supervise_args(&with_old).unwrap()
                       .old_version.as_deref(), Some("0.6.0"));
        let mut bad_old = good.clone();
        bad_old.push(enc("old_version", "v0.6"));
        assert!(parse_supervise_args(&bad_old).is_err());
        // Cross-check VERSION.bak: mismatch gagal, VERSION.bak absen
        // old_version jadi expected, tanpa old_version pakai file.
        assert!(supervisor_rollback_expected(
            Some("0.6.0"), Some("0.9.0")).is_err());
        assert_eq!(supervisor_rollback_expected(
            Some("0.6.0"), Some("0.6.0")).unwrap().as_deref(),
            Some("0.6.0"));
        assert_eq!(supervisor_rollback_expected(
            Some("0.6.0"), None).unwrap().as_deref(), Some("0.6.0"));
        assert_eq!(supervisor_rollback_expected(
            None, Some("0.6.0")).unwrap().as_deref(), Some("0.6.0"));
        assert_eq!(supervisor_rollback_expected(None, None).unwrap(), None);
    }
    #[test]
    fn log_row_strip_control_satu_baris() {
        let s = fmt_log_row(0, "cust\x1b[31mom:1", "model\nx", 200, 3132,
                            "key\x07", "ok");
        assert!(!s.contains('\n') && !s.contains('\x1b') && !s.contains('\x07'));
        assert!(s.contains("status=200") && s.contains("3132ms"));
    }
    #[test]
    fn listener_tcp_dan_tcp6_semua_alamat() {
        // Port 20128 = 0x4EA0. Semua listener port dihitung: loopback,
        // wildcard, alamat spesifik, ::1, :: — bukan hanya 127.0.0.1.
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 0100007F:4EA0 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 111\n\
             1: 00000000:4EA0 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 222\n\
             2: 0101A8C0:4EA0 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 333\n\
             3: 0100007F:4EA0 0100007F:1234 01 00000000:00000000 00:00000000 00000000  1000        0 444\n\
             4: 0100007F:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555\n";
        assert_eq!(parse_listening_inodes(tcp, 20128), vec!["111", "222", "333"]);
        let tcp6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 00000000000000000000000001000000:4EA0 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 666\n\
             1: 00000000000000000000000000000000:4EA0 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 777\n\
             2: 000080FE000000000000000001000000:4EA0 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 888\n";
        assert_eq!(parse_listening_inodes(tcp6, 20128), vec!["666", "777", "888"]);
        assert!(parse_listening_inodes(tcp6, 80).is_empty());
    }
    #[test]
    fn lock_owner_start_time_angka_dan_string() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-locknum-test-{}-{}", std::process::id(), random_hex(6)));
        let lock_dir = dir.join(".operation.lock");
        std::fs::create_dir_all(&lock_dir).unwrap();
        // Kontrak shell: start_time angka JSON, created string.
        std::fs::write(lock_dir.join("owner.json"),
            r#"{"pid":123,"start_time":98765,"exe":"/bin/sh","op":"update","created":"1700000000","token":"abcdef0123456789abcdef0123456789"}"#)
            .unwrap();
        let owner = read_lock_owner(&lock_dir).unwrap();
        assert_eq!(owner.start_time, "98765");
        assert_eq!(owner.created, 1700000000);
        // String tetap diterima; leading zero ditolak.
        std::fs::write(lock_dir.join("owner.json"),
            r#"{"pid":"123","start_time":"98765","exe":"/bin/sh","op":"update","created":1700000000,"token":"abcdef0123456789abcdef0123456789"}"#)
            .unwrap();
        assert_eq!(read_lock_owner(&lock_dir).unwrap().start_time, "98765");
        std::fs::write(lock_dir.join("owner.json"),
            r#"{"pid":123,"start_time":"098765","exe":"/bin/sh","op":"update","created":1,"token":"abcdef0123456789abcdef0123456789"}"#)
            .unwrap();
        assert!(read_lock_owner(&lock_dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
        // Pidfile start_time angka juga diterima.
        let pf = parse_pidfile_text(
            r#"{"pid":1,"port":20128,"data_dir":"/d","exe":"/e","start_time":4242,"version":"0.9.0"}"#)
            .unwrap();
        assert_eq!(pf.start_time.as_deref(), Some("4242"));
        assert!(parse_pidfile_text("0123 20128").is_err());
        assert!(parse_pidfile_text("123 020128").is_err());
    }
    #[test]
    fn already_latest_reacquire_lock_segar() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-reacquire-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        // Server adopt lock (token sama, pid server) lalu mati/melepas:
        // guard CLI phantom, reacquire wajib dapat lock segar token baru.
        let lock = acquire_operation_lock_in(&dir_s, "update", 10).unwrap();
        let lock_dir = lock_dir_in(&dir_s);
        let mut owner = read_lock_owner(&lock_dir).unwrap();
        let old_token = owner.token.clone();
        owner.pid = 999_999;
        owner.start_time = "1".into();
        write_lock_owner(&lock_dir, &owner).unwrap();
        let fresh = reacquire_fresh_lock_in(Some(lock), &dir_s, "update", 10, 5)
            .unwrap();
        assert_ne!(fresh.token(), old_token);
        assert_eq!(read_lock_owner(&lock_dir).unwrap().pid, std::process::id());
        // Lock dipegang identitas hidup lain: reacquire gagal, lock utuh,
        // pemanggil tidak boleh restart.
        let mut other = read_lock_owner(&lock_dir).unwrap();
        other.token = "f".repeat(32);
        write_lock_owner(&lock_dir, &other).unwrap();
        let err = match reacquire_fresh_lock_in(Some(fresh), &dir_s, "update", 10, 2) {
            Ok(_) => panic!("reacquire harus gagal saat lock dipegang lain"),
            Err(e) => e,
        };
        assert!(err.contains("Restart dibatalkan"), "{}", err);
        assert_eq!(read_lock_owner(&lock_dir).unwrap().token, "f".repeat(32));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn key_candidates_db_dan_env_untuk_proof() {
        assert_eq!(key_candidates_from(Some("env-key".into()), Some("db-key".into())),
                   vec!["db-key", "env-key"]);
        assert_eq!(key_candidates_from(Some("sama".into()), Some("sama".into())),
                   vec!["sama"]);
        assert_eq!(key_candidates_from(Some("env".into()), None), vec!["env"]);
        assert_eq!(key_candidates_from(None, Some("db".into())), vec!["db"]);
        assert!(key_candidates_from(None, None).is_empty());
        assert!(key_candidates_from(Some("".into()), Some("".into())).is_empty());
        // Proof dengan key DB lulus walau key env beda: kandidat dicoba
        // semua, key yang dikirim hanya yang terbukti.
        let target = Target {
            pid: 123, port: 20128, data_dir: "/data/x".into(),
            exe: "/home/u/nekorouter".into(), start_time: "98765".into(),
            version: Some("0.9.0".into()), legacy: false,
        };
        let challenge = "b".repeat(64);
        let proof = health_proof("db-key", &challenge, 123, "0.9.0",
                                 20128, "/data/x", "98765");
        let health = json!({"ok":true,"pid":123,"port":20128,"version":"0.9.0",
                            "data_dir":"/data/x","start_time":"98765","proof":proof});
        let candidates = key_candidates_from(
            Some("env-key-salah".into()), Some("db-key".into()));
        let proved: Vec<&String> = candidates.iter()
            .filter(|k| verify_health_identity(&target, &health, &challenge, k).is_ok())
            .collect();
        assert_eq!(proved, vec![&"db-key".to_string()]);
    }
    #[test]
    fn clean_strip_bidi_dan_control() {
        let s = clean("a\u{202e}b\u{2066}c\u{200f}d\u{061c}e\x1b[31mf\ng\u{feff}");
        assert_eq!(s, "abcde[31mfg");
        assert!(!s.chars().any(|c| is_bidi_control(c) || c.is_control()));
    }
    #[test]
    fn semver_exact_file_dan_health_legacy() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-semver-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("VERSION");
        std::fs::write(&path, "0.9.0\n").unwrap();
        assert_eq!(read_version_file(&path).unwrap().as_deref(), Some("0.9.0"));
        for bad in [" 0.9.0\n", "0.9.0 \n", "v0.9.0\n", "0.9\n", "0.09.0\n",
                    "0.9.0-beta\n", "0.9.0\n\n"] {
            std::fs::write(&path, bad).unwrap();
            assert!(read_version_file(&path).is_err(), "{:?} harus ditolak", bad);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(legacy_health_version(
            &json!({"ok":true,"version":"0.6.0"}), Some("0.6.0")).unwrap(), "0.6.0");
        assert!(legacy_health_version(
            &json!({"ok":true,"version":"0.6.1"}), Some("0.6.0")).is_err());
        assert!(legacy_health_version(
            &json!({"ok":true,"version":"v0.6.0"}), None).is_err());
        assert!(legacy_health_version(
            &json!({"ok":false,"version":"0.6.0"}), None).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn trusted_bin_canonical_symlink_dan_owner() {
        use std::os::unix::fs::PermissionsExt;
        assert!(trusted_owner_ok(0, Some(1000)));
        assert!(trusted_owner_ok(1000, Some(1000)));
        assert!(!trusted_owner_ok(1001, Some(1000)));
        let base = std::env::temp_dir().join(format!(
            "nekorouter-trusted-test-{}-{}", std::process::id(), random_hex(6)));
        let trusted = base.join("bin");
        let outside = base.join("outside");
        std::fs::create_dir_all(&trusted).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let real = trusted.join("realtool");
        std::fs::write(&real, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let evil = outside.join("eviltool");
        std::fs::write(&evil, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&evil, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Symlink di dalam dir tepercaya ke target di dir yang sama: ok.
        std::os::unix::fs::symlink(&real, trusted.join("aliastool")).unwrap();
        // Symlink keluar dir tepercaya: ditolak.
        std::os::unix::fs::symlink(&evil, trusted.join("eviltool")).unwrap();
        let dirs = vec![trusted.clone()];
        let euid = own_uid();
        assert_eq!(trusted_bin_in("realtool", &dirs, euid),
                   std::fs::canonicalize(&real).ok());
        assert_eq!(trusted_bin_in("aliastool", &dirs, euid),
                   std::fs::canonicalize(&real).ok());
        assert!(trusted_bin_in("eviltool", &dirs, euid).is_none());
        assert!(trusted_bin_in("../outside/eviltool", &dirs, euid).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }
    #[cfg(unix)]
    #[test]
    fn run_timeout_tidak_menggantung_cucu_pipe() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-timeout-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hang.sh");
        std::fs::write(&script,
            "#!/bin/sh\n(sleep 10) &\necho mulai\nsleep 10\n").unwrap();
        std::fs::set_permissions(&script,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        let out = run_timeout(&script, &[], 1);
        assert!(out.is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(5),
                "run_timeout menggantung {:?}", start.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(unix)]
    #[test]
    fn offline_target_exe_stale_beda() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-offline-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let current = dir.join("current");
        let stale_exe = dir.join("stale-exe");
        for p in [&current, &stale_exe] {
            std::fs::write(p, "x").unwrap();
            std::fs::set_permissions(p,
                std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let pf = Pidfile { pid: 999_999, port: 20128, data_dir: Some("/d".into()),
                           exe: Some(stale_exe.to_string_lossy().into_owned()),
                           start_time: Some("1".into()),
                           version: Some("0.9.0".into()), legacy: false };
        // Exe stale terverifikasi menjadi target, bukan current_exe.
        assert_eq!(offline_target_exe(Some(&pf), &current).unwrap(),
                   std::fs::canonicalize(&stale_exe).unwrap());
        // Exe stale hilang: error, current tidak diganti membabi buta.
        let mut pf_missing = pf.clone();
        pf_missing.exe = Some(dir.join("hilang").to_string_lossy().into_owned());
        assert!(offline_target_exe(Some(&pf_missing), &current).is_err());
        // Tanpa stale / stale legacy tanpa exe: current_exe.
        assert_eq!(offline_target_exe(None, &current).unwrap(),
                   std::fs::canonicalize(&current).unwrap());
        let mut pf_legacy = pf.clone();
        pf_legacy.exe = None;
        pf_legacy.legacy = true;
        assert_eq!(offline_target_exe(Some(&pf_legacy), &current).unwrap(),
                   std::fs::canonicalize(&current).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn ensure_serve_stale_boleh_listener_asing_tidak() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-serve-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = listener.local_addr().unwrap().port();
        drop(listener);
        // Pidfile stale (pid mati): boleh lanjut.
        std::fs::write(dir.join("server.pid"),
                       format!("999999 {}\n", free_port)).unwrap();
        assert!(ensure_no_running_server_for_serve_in(&dir_s, free_port).is_ok());
        // Listener asing tanpa pidfile target: ditolak.
        let listener = std::net::TcpListener::bind(
            format!("127.0.0.1:{}", free_port)).unwrap();
        std::fs::remove_file(dir.join("server.pid")).unwrap();
        assert!(ensure_no_running_server_for_serve_in(&dir_s, free_port).is_err());
        drop(listener);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn smoke_legacy_start_health_dan_stop() {
        // Fake binary legacy 0.6.0: pidfile "pid port", health polos.
        let base = std::env::temp_dir().join(format!(
            "nekorouter-legacy-test-{}-{}", std::process::id(), random_hex(6)));
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let src = base.join("fake.rs");
        std::fs::write(&src, r#"
use std::io::{Read, Write};
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("version") {
        println!("v0.6.0");
        return;
    }
    let data = std::env::var("DATA_DIR").unwrap();
    let port: u16 = std::env::var("PORT").unwrap().parse().unwrap();
    std::fs::write(format!("{}/server.pid", data),
                   format!("{} {}\n", std::process::id(), port)).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
    for stream in listener.incoming() {
        if let Ok(mut s) = stream {
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf);
            let body = "{\"ok\":true,\"version\":\"0.6.0\"}";
            let _ = s.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body).as_bytes());
        }
    }
}
"#).unwrap();
        let exe = base.join("nekorouter");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let compiled = std::process::Command::new(&rustc)
            .args(["-O", "-o"]).arg(&exe).arg(&src)
            .status().expect("jalankan rustc untuk fake legacy");
        assert!(compiled.success(), "kompilasi fake legacy gagal");
        // Probe version binary arch sama host.
        assert_eq!(probe_binary_version(&exe, &data.to_string_lossy(), 20128)
                       .unwrap().as_deref(), Some("0.6.0"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = listener.local_addr().unwrap().port();
        drop(listener);
        let data_s = data.to_string_lossy().into_owned();
        // Start mode legacy expected lama: pidfile legacy + socket/exe/argv
        // + health polos version cocok, stabil 3 detik.
        let pid = start_background_verified_mode_in(
            &exe, Some("0.6.0"), StartMode::Legacy, &data_s, free_port)
            .expect("legacy start harus terverifikasi");
        assert!(process_alive(pid));
        assert_eq!(plain_health(free_port)
                       .and_then(|h| legacy_health_version(&h, Some("0.6.0")).ok())
                       .as_deref(), Some("0.6.0"));
        // Serve kedua ditolak; start ulang ditolak TANPA membunuh server
        // legacy sehat yang sedang jalan.
        assert!(ensure_no_running_server_for_serve_in(&data_s, free_port).is_err());
        assert!(start_background_verified_mode_in(
            &exe, Some("0.6.0"), StartMode::Legacy, &data_s, free_port).is_err());
        assert!(process_alive(pid), "server legacy sehat tidak boleh dibunuh");
        // Stop legacy lewat SIGTERM terverifikasi.
        assert!(stop_locked(&data_s, free_port, None).unwrap());
        assert!(!process_alive(pid));
        // Start auto tanpa expected juga menerima legacy (rollback tanpa
        // VERSION.bak), lalu stop lagi.
        let pid2 = start_background_verified_in(&exe, None, &data_s, free_port)
            .expect("auto start legacy harus terverifikasi");
        assert!(process_alive(pid2));
        assert!(stop_locked(&data_s, free_port, None).unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn trusted_dirs_prefix_hanya_termux_asli() {
        // PREFIX sembarangan diabaikan; hanya prefix Termux persis.
        for prefix in [None, Some("/tmp/evil"), Some("/data/data/com.termux/files/usr/"),
                       Some("/data/data/com.termux/files/usr/../usr"),
                       Some("data/data/com.termux/files/usr")] {
            let dirs = trusted_dirs(prefix);
            assert_eq!(dirs, vec![PathBuf::from("/usr/bin"),
                                  PathBuf::from("/bin")],
                       "PREFIX {:?} harus diabaikan", prefix);
        }
        assert_eq!(trusted_dirs(Some("/data/data/com.termux/files/usr")),
                   vec![PathBuf::from("/data/data/com.termux/files/usr/bin"),
                        PathBuf::from("/usr/bin"), PathBuf::from("/bin")]);
    }
    #[test]
    fn kill_grup_scan_kosong_tidak_kill_pgid_mentah() {
        // Scan kosong / grup lain: tidak ada korban, pgid tidak
        // ditambahkan mentah (PID reuse tidak mengenai proses lain).
        assert!(process_group_victims(4242, 100, &[]).is_empty());
        assert!(process_group_victims(4242, 100,
                                      &[(4242, 9999), (100, 4242)]).is_empty());
        assert_eq!(process_group_victims(
            4242, 100, &[(4242, 4242), (4243, 4242), (5555, 1111)]),
            vec![4242, 4243]);
        // pgid tidak ada: return cepat tanpa membunuh apa pun.
        kill_process_group(999_999);
    }
    #[test]
    fn challenge_429_retry_retry_after_proof_tetap_wajib() {
        use std::time::Duration;
        // Delay murni: Retry-After dihormati, budget total 3 detik.
        assert_eq!(challenge_429_delay(Some(Duration::from_secs(1)), 0,
                                       Duration::ZERO),
                   Some(Duration::from_secs(1)));
        assert_eq!(challenge_429_delay(Some(Duration::from_secs(10)), 0,
                                       Duration::ZERO), None);
        assert_eq!(challenge_429_delay(None, 0, Duration::ZERO),
                   Some(Duration::from_millis(250)));
        assert_eq!(challenge_429_delay(None, 9, Duration::from_millis(2900)),
                   None);
        assert_eq!(parse_retry_after(
            "HTTP/1.1 429 Too Many\r\nRetry-After: 1\r\n\r\n"),
            Some(Duration::from_secs(1)));
        let target = Target {
            pid: 123, port: 20128, data_dir: "/data/x".into(),
            exe: "/home/u/nekorouter".into(), start_time: "98765".into(),
            version: Some("0.9.0".into()), legacy: false,
        };
        let candidates = vec!["kunci-uji".to_string()];
        // 429 dua kali (Retry-After 0 -> jeda minimum) lalu 200 proof
        // valid untuk challenge segar terakhir: sukses.
        let mut calls = 0;
        let (health, key) = challenge_health_with(&target, &candidates,
            |challenge| {
                calls += 1;
                if calls <= 2 {
                    return Some((429, "{}".into(), Some(Duration::ZERO)));
                }
                let proof = health_proof("kunci-uji", challenge, 123,
                                         "0.9.0", 20128, "/data/x", "98765");
                Some((200, json!({"ok":true,"pid":123,"port":20128,
                    "version":"0.9.0","data_dir":"/data/x",
                    "start_time":"98765","proof":proof}).to_string(), None))
            }).unwrap();
        assert_eq!(calls, 3);
        assert_eq!(key, "kunci-uji");
        assert_eq!(health["version"].as_str(), Some("0.9.0"));
        // Sesudah 429, proof salah tetap ditolak (retry tidak
        // melonggarkan verifikasi).
        let mut calls2 = 0;
        let err = challenge_health_with(&target, &candidates, |_| {
            calls2 += 1;
            if calls2 == 1 {
                return Some((429, "{}".into(), Some(Duration::ZERO)));
            }
            Some((200, json!({"ok":true,"pid":123,"port":20128,
                "version":"0.9.0","data_dir":"/data/x",
                "start_time":"98765","proof":"00".repeat(32)}).to_string(),
                None))
        }).unwrap_err();
        assert!(err.contains("proof"), "{}", err);
    }
    #[test]
    fn lantai_version_hilang_fail_closed_kecuali_hash_sama() {
        let exe = Path::new("/home/u/nekorouter");
        // Hash disk sama proses ini: lantai versi proses.
        let (label, floor) = missing_version_decision(
            exe, "aaa", Some("aaa"), "0.9.0", None).unwrap();
        assert_eq!(floor, (0, 9, 0));
        assert!(label.contains("hash disk sama"));
        // Hash disk sama server berjalan: lantai versi health server.
        let (_, floor) = missing_version_decision(
            exe, "bbb", Some("aaa"), "0.9.0",
            Some(("bbb", "0.6.0"))).unwrap();
        assert_eq!(floor, (0, 6, 0));
        // Hash beda semua / tidak ada proses: tolak berinstruksi,
        // tanpa probe.
        for server in [None, Some(("ccc", "0.6.0"))] {
            let err = missing_version_decision(
                exe, "bbb", Some("aaa"), "0.9.0", server).unwrap_err();
            assert!(err.contains("fail-closed"), "{}", err);
            assert!(err.contains("VERSION"), "{}", err);
            assert!(err.contains("one-liner install"), "{}", err);
        }
        // File: VERSION absen + disk ada + hash beda = Err; VERSION ada
        // = Ok(None); disk absen = Ok(None).
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-floor-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("nekorouter");
        std::fs::write(&disk, b"binary-disk").unwrap();
        assert!(check_missing_version_floor(
            &disk, Some("hash-proses-lain"), None).is_err());
        let disk_hash = sha256_file(&disk).unwrap();
        assert!(check_missing_version_floor(
            &disk, Some(&disk_hash), None).unwrap().is_some());
        std::fs::write(dir.join("VERSION"), "0.6.0\n").unwrap();
        assert!(check_missing_version_floor(
            &disk, Some("hash-proses-lain"), None).unwrap().is_none());
        assert!(check_missing_version_floor(
            &dir.join("tidak-ada"), None, None).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn backup_version_terbukti_hash_menang_atas_file() {
        // Hash sama image server legacy: versi health server, walau
        // VERSION lama tidak ada.
        assert_eq!(determine_backup_version(
            None, Some("h1"), Some("h2"), Some(("h1", "0.6.0")))
            .as_deref(), Some("0.6.0"));
        // Hash sama proses ini menang atas klaim file VERSION.
        assert_eq!(determine_backup_version(
            Some("0.6.0"), Some("h1"), Some("h1"), None)
            .as_deref(), Some(VERSION));
        // Tanpa bukti hash: file VERSION; tanpa keduanya: None.
        assert_eq!(determine_backup_version(
            Some("0.6.0"), Some("h1"), Some("h2"), Some(("h3", "0.7.0")))
            .as_deref(), Some("0.6.0"));
        assert_eq!(determine_backup_version(None, Some("h1"), Some("h2"),
                                            None), None);
    }
    #[cfg(unix)]
    #[test]
    fn commit_tulis_metadata_backup_dan_version_bak() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "nekorouter-commit-test-{}-{}", std::process::id(), random_hex(6)));
        let data = base.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let exe = base.join("nekorouter");
        // Binary legacy asli adalah ELF; fixture teks ditolak.
        let legacy_elf = elf_fixture(b"binary-legacy-0.6.0");
        std::fs::write(&exe, &legacy_elf).unwrap();
        std::fs::set_permissions(&exe,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(base.join("VERSION"), "0.6.0\n").unwrap();
        let staged = stage_replace(&exe, b"binary-baru-0.9.0", None).unwrap();
        staged.commit("0.9.0", &data.to_string_lossy()).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"binary-baru-0.9.0");
        let bak = bak_path(&exe);
        assert_eq!(std::fs::read(&bak).unwrap(), legacy_elf);
        assert_eq!(std::fs::read_to_string(base.join("VERSION")).unwrap(),
                   "0.9.0\n");
        assert_eq!(std::fs::read_to_string(base.join("VERSION.bak")).unwrap(),
                   "0.6.0\n");
        let meta_path = data.join("update-backup.json");
        let meta: Value = serde_json::from_str(
            &std::fs::read_to_string(&meta_path).unwrap()).unwrap();
        assert_eq!(meta["version"].as_str(), Some("0.6.0"));
        assert_eq!(meta["sha256"].as_str(),
                   Some(sha256_file(&bak).unwrap().as_str()));
        assert_eq!(meta["exe"].as_str(),
                   Some(exe.to_string_lossy().as_ref()));
        assert_eq!(meta["bak"].as_str(),
                   Some(bak.to_string_lossy().as_ref()));
        assert_eq!(std::fs::metadata(&meta_path).unwrap()
                       .permissions().mode() & 0o777, 0o600);
        // Gagal tulis metadata (DATA_DIR berupa file) tidak membatalkan
        // commit: exe terganti dan VERSION.bak tetap ditulis.
        let base2 = base.join("kedua");
        std::fs::create_dir_all(&base2).unwrap();
        let exe2 = base2.join("nekorouter");
        std::fs::write(&exe2, &legacy_elf).unwrap();
        std::fs::set_permissions(&exe2,
            std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(base2.join("VERSION"), "0.6.0\n").unwrap();
        let data_file = base2.join("data-bukan-dir");
        std::fs::write(&data_file, b"x").unwrap();
        let staged2 = stage_replace(&exe2, b"baru", None).unwrap();
        staged2.commit("0.9.0", &data_file.to_string_lossy()).unwrap();
        assert_eq!(std::fs::read(&exe2).unwrap(), b"baru");
        assert_eq!(std::fs::read_to_string(base2.join("VERSION.bak"))
                       .unwrap(), "0.6.0\n");
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn probe_terisolasi_legacy_serve_di_temp_gagal_bersih() {
        // Fake: nama mengandung "legacy" = argumen apa pun dianggap
        // serve (tulis pidfile ke DATA_DIR, bind PORT, tidur). Selain
        // itu catat env ke file tetap lalu cetak v0.9.0.
        let base = std::env::temp_dir().join(format!(
            "nekorouter-probe-test-{}-{}", std::process::id(), random_hex(6)));
        let real_data = base.join("real-data");
        std::fs::create_dir_all(&real_data).unwrap();
        let record = base.join("env-record.txt");
        let src = base.join("fake.rs");
        std::fs::write(&src, format!(r#"
fn main() {{
    let exe = std::env::current_exe().unwrap();
    let name = exe.file_name().unwrap().to_string_lossy().into_owned();
    let data = std::env::var("DATA_DIR").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let port = std::env::var("PORT").unwrap_or_default();
    let secret = std::env::var("NEKOROUTE_PROBE_SECRET")
        .unwrap_or_else(|_| "ABSENT".into());
    let cwd = std::env::current_dir().unwrap()
        .to_string_lossy().into_owned();
    std::fs::write({record:?}, format!(
        "data={{}}\nhome={{}}\nport={{}}\nsecret={{}}\ncwd={{}}\n",
        data, home, port, secret, cwd)).unwrap();
    if name.contains("legacy") {{
        std::fs::write(format!("{{}}/server.pid", data),
                       format!("{{}} {{}}\n", std::process::id(), port))
            .unwrap();
        let _listener = std::net::TcpListener::bind(
            ("127.0.0.1", port.parse::<u16>().unwrap())).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }}
    println!("v0.9.0");
}}
"#, record = record.to_string_lossy())).unwrap();
        let exe = base.join("nekorouter");
        let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let compiled = std::process::Command::new(&rustc)
            .args(["-O", "-o"]).arg(&exe).arg(&src)
            .status().expect("jalankan rustc untuk fake probe");
        assert!(compiled.success(), "kompilasi fake probe gagal");
        let legacy = base.join("legacy-nekorouter");
        std::fs::copy(&exe, &legacy).unwrap();
        std::env::set_var("NEKOROUTE_PROBE_SECRET", "jangan-diwarisi");
        // Probe normal: env bersih, DATA_DIR/HOME temp, port bebas.
        let real_port = 20128u16;
        let version = probe_binary_version(
            &exe, &real_data.to_string_lossy(), real_port).unwrap();
        assert_eq!(version.as_deref(), Some("0.9.0"));
        let rec = std::fs::read_to_string(&record).unwrap();
        assert!(rec.contains("secret=ABSENT"), "env diwarisi: {}", rec);
        assert!(!rec.contains(&format!("data={}",
                                       real_data.to_string_lossy())),
                "DATA_DIR asli dipakai: {}", rec);
        assert!(rec.contains(".nekorouter-probe."), "bukan temp: {}", rec);
        assert!(!rec.contains(&format!("port={}", real_port)),
                "port asli dipakai: {}", rec);
        // Legacy serve: gagal bersih (timeout), data asli tidak
        // tersentuh, temp probe dibersihkan.
        let err = probe_binary_version(
            &legacy, &real_data.to_string_lossy(), real_port).unwrap_err();
        std::env::remove_var("NEKOROUTE_PROBE_SECRET");
        assert!(err.contains("timeout"), "{}", err);
        assert!(!real_data.join("server.pid").exists(),
                "legacy menyentuh DATA_DIR asli");
        let leftovers: Vec<String> = std::fs::read_dir(&base).unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".nekorouter-probe."))
            .collect();
        assert!(leftovers.is_empty(), "temp probe tersisa: {:?}", leftovers);
        let _ = std::fs::remove_dir_all(&base);
    }
    #[test]
    fn proses_tidak_ada_bukan_hidup() {
        assert!(!process_alive(999_999));
        assert!(own_start_time().is_some());
    }
    #[test]
    fn fase_c_log_timestamp_utc_dan_df_parsing_aman() {
        assert_eq!(fmt_log_ts(0), None);
        assert_eq!(fmt_log_ts(-5), None);
        assert_eq!(fmt_log_ts(1_700_000_000).as_deref(),
                   Some("2023-11-14 22:13:20 UTC"));
        assert_eq!(fmt_log_ts(1_735_689_600).as_deref(),
                   Some("2025-01-01 00:00:00 UTC"));
        let row = fmt_log_row(1_700_000_000, "custom:1", "m", 200, 12, "", "ok");
        assert!(row.contains("[2023-11-14 22:13:20 UTC]"), "{}", row);
        // df -kP biasa, mount ber-spasi, filesystem ber-spasi, wrap.
        assert_eq!(parse_df_avail_kb(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n             /dev/block/dm-1 1000000 400000 600000 40% /data"), Some(600000));
        assert_eq!(parse_df_avail_kb(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n             /dev/fuse 1000000 400000 123456 88% /storage/emulated/0/My Files"),
            Some(123456));
        assert_eq!(parse_df_avail_kb(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n             nama filesystem panjang sekali\n 1000000 400000 777 100% /data"),
            Some(777));
        assert_eq!(parse_df_avail_kb("df: /x: No such file"), None);
        assert_eq!(parse_df_avail_kb(""), None);
    }
    #[test]
    fn fase_c_doctor_hitung_custom_saja() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE pool_keys(owner TEXT, enabled INTEGER, cooldown_until INTEGER);\
             CREATE TABLE custom_providers(id INTEGER, enabled INTEGER);").unwrap();
        let now = now_secs();
        // custom:1 key sehat (aktif), custom:2 nonaktif (tidak
        // dihitung), custom:3 semua cooldown (istirahat), custom:4
        // tanpa key (aktif), custom:5 key nonaktif (bukan aktif,
        // bukan istirahat), owner bukan custom tidak dihitung.
        for (owner, enabled, cooldown) in [
            ("bukan-custom", 1, 0),
            ("custom:1", 1, 0), ("custom:2", 1, 0),
            ("custom:3", 1, now + 3600), ("custom:5", 0, 0),
        ] {
            db.execute("INSERT INTO pool_keys VALUES(?1,?2,?3)",
                       params![owner, enabled, cooldown]).unwrap();
        }
        db.execute_batch(
            "INSERT INTO custom_providers VALUES(1,1);\
             INSERT INTO custom_providers VALUES(2,0);\
             INSERT INTO custom_providers VALUES(3,1);\
             INSERT INTO custom_providers VALUES(4,1);\
             INSERT INTO custom_providers VALUES(5,1);").unwrap();
        let (active, resting, total, healthy, enabled) =
            doctor_custom_counts(&db);
        assert_eq!(active, 2, "custom:1 sehat + custom:4 tanpa key");
        assert_eq!(resting, 1, "custom:3 cooldown = istirahat, bukan aktif");
        assert_eq!(total, 5);
        assert_eq!(healthy, 1, "owner bukan custom/custom nonaktif tidak masuk key sehat");
        assert_eq!(enabled, 2);
        // DB lama tanpa tabel custom_providers: semua 0, bukan error.
        let kosong = Connection::open_in_memory().unwrap();
        assert_eq!(doctor_custom_counts(&kosong), (0, 0, 0, 0, 0));
    }
    #[test]
    fn fase_c_rollback_swap_dan_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-rollback-test-{}-{}", std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = bak_path(&exe);
        let elf = |marker: &[u8]| -> Vec<u8> { elf_fixture(marker) };
        std::fs::write(&exe, elf(b"binary-baru")).unwrap();
        std::fs::write(&bak, elf(b"binary-lama")).unwrap();
        swap_exe_bak(&exe, &bak).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), elf(b"binary-lama"));
        assert_eq!(std::fs::read(&bak).unwrap(), elf(b"binary-baru"));
        // Tukar lagi = kembali (reversibel).
        swap_exe_bak(&exe, &bak).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), elf(b"binary-baru"));
        // Metadata hanya dipercaya bila hash cocok isi bak persis.
        let bak_hash = sha256_file(&bak).unwrap();
        std::fs::write(dir.join("update-backup.json"), format!(
            "{{\"version\":\"0.10.1\",\"sha256\":\"{}\",\"exe\":\"x\",\"bak\":\"y\"}}",
            bak_hash)).unwrap();
        assert_eq!(metadata_bak_version(&dir.to_string_lossy(), &bak_hash)
                   .as_deref(), Some("0.10.1"));
        assert_eq!(metadata_bak_version(&dir.to_string_lossy(), &"0".repeat(64)),
                   None);
        assert!(help_text().contains("rollback"));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn review2_doctor_owner_bukan_custom_diabaikan_dan_rollback_metadata_probe() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE pool_keys(owner TEXT, enabled INTEGER, cooldown_until INTEGER);\
             CREATE TABLE custom_providers(id INTEGER, enabled INTEGER);\
             INSERT INTO pool_keys VALUES('bukan-custom',1,0);").unwrap();
        // Key sehat milik owner di luar custom terdaftar tidak
        // membuat apa pun aktif/istirahat/total.
        assert_eq!(doctor_custom_counts(&db), (0, 0, 0, 0, 0));
        db.execute_batch(
            "INSERT INTO custom_providers VALUES(1,1);").unwrap();
        let (active, resting, total, _, _) = doctor_custom_counts(&db);
        assert_eq!((active, resting, total), (1, 0, 1),
            "custom aktif tanpa key harus aktif");
        // Rollback metadata >=0.9 wajib probe: bak bukan binary
        // valid, metadata hash-cocok tetap ditolak.
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-review2-rollback-{}-{}",
            std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = bak_path(&exe);
        std::fs::write(&exe, b"binary-baru").unwrap();
        std::fs::write(&bak, b"bukan binary").unwrap();
        let bak_hash = sha256_file(&bak).unwrap();
        std::fs::write(dir.join("update-backup.json"), format!(
            "{{\"version\":\"0.11.0\",\"sha256\":\"{}\",\"exe\":\"x\",\"bak\":\"y\"}}",
            bak_hash)).unwrap();
        let err = resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).unwrap_err();
        assert!(err.contains("metadata"), "error rollback metadata: {}", err);
        // Metadata legacy dengan bak bukan ELF tetap ditolak.
        std::fs::write(dir.join("update-backup.json"), format!(
            "{{\"version\":\"0.8.0\",\"sha256\":\"{}\",\"exe\":\"x\",\"bak\":\"y\"}}",
            bak_hash)).unwrap();
        assert!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).is_err(),
            "bak bukan ELF diterima walau legacy");
        // Bak ELF legacy yang tidak menjawab version diterima.
        let elf = elf_fixture(b"binary-legacy");
        std::fs::write(&bak, &elf).unwrap();
        let bak_hash = sha256_file(&bak).unwrap();
        std::fs::write(dir.join("update-backup.json"), format!(
            "{{\"version\":\"0.8.0\",\"sha256\":\"{}\",\"exe\":\"x\",\"bak\":\"y\"}}",
            bak_hash)).unwrap();
        assert_eq!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).unwrap(), "0.8.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review3_rollback_version_probe_hash() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-review3-rollback-{}-{}",
            std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = bak_path(&exe);
        std::fs::write(&exe, b"binary-baru").unwrap();
        std::fs::write(&bak, b"bukan binary").unwrap();
        // Klaim >=0.9 di VERSION.bak tapi isi bak tidak bisa
        // di-probe: ditolak, tidak dipercaya membabi buta.
        std::fs::write(dir.join("VERSION.bak"), "0.11.0\n").unwrap();
        assert!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).is_err());
        // Klaim legacy tapi bak bukan ELF: ditolak.
        std::fs::write(dir.join("VERSION.bak"), "0.8.0\n").unwrap();
        assert!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).is_err(),
            "bak bukan ELF diterima walau VERSION.bak legacy");
        // Bak ELF legacy tidak menjawab version: diterima
        // (binary legacy memang tidak menjawab).
        let elf = elf_fixture(b"binary-legacy");
        std::fs::write(&bak, &elf).unwrap();
        assert_eq!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).unwrap(), "0.8.0");
        // Metadata symlink tidak dibaca.
        let bak_hash = sha256_file(&bak).unwrap();
        let target = dir.join("meta-target.json");
        std::fs::write(&target, format!(
            "{{\"version\":\"0.11.0\",\"sha256\":\"{}\"}}", bak_hash)).unwrap();
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(dir.join("update-backup.json"));
            std::os::unix::fs::symlink(&target, dir.join("update-backup.json")).unwrap();
            assert_eq!(metadata_bak_version(&dir.to_string_lossy(), &bak_hash), None,
                "metadata symlink dibaca");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn review4_rollback_bak_bukan_elf_ditolak_walau_legacy() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-review4-rollback-{}-{}",
            std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = bak_path(&exe);
        std::fs::write(&exe, b"exe-utuh").unwrap();
        std::fs::write(&bak, b"bukan elf sama sekali").unwrap();
        std::fs::write(dir.join("VERSION.bak"), "0.8.0\n").unwrap();
        // Resolve, swap, dan rollback file semua menolak; exe utuh.
        assert!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).is_err());
        assert!(swap_exe_bak(&exe, &bak).is_err());
        assert!(rollback_exe_files(&exe, &bak, Some("0.8.0")).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"exe-utuh");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review5_rollback_elf_terpotong_salah_arch_legacy_ditolak() {
        let dir = std::env::temp_dir().join(format!(
            "nekorouter-review5-rollback-{}-{}",
            std::process::id(), random_hex(6)));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nekorouter");
        let bak = bak_path(&exe);
        let exe_bytes = elf_fixture(b"binary-baru");
        std::fs::write(&exe, &exe_bytes).unwrap();
        std::fs::write(dir.join("VERSION.bak"), "0.6.0\n").unwrap();
        let valid = elf_fixture(b"binary-legacy");
        assert!(validate_executable_elf_bytes(&valid).is_ok());
        // Bak utuh legacy diterima resolve + rollback file.
        std::fs::write(&bak, &valid).unwrap();
        assert_eq!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).unwrap(), "0.6.0");
        // Varian rusak: terpotong ukuran, header saja dipadatkan
        // (phnum 0), segment melewati EOF, salah arch, class salah,
        // e_type bukan executable. Semua ditolak walau VERSION.bak
        // mengklaim legacy, dan exe tidak diganti.
        let mut header_only = vec![0u8; 1024 * 1024];
        header_only[..64].copy_from_slice(&valid[..64]);
        header_only[56..58].copy_from_slice(&0u16.to_le_bytes());
        let mut segment_beyond = valid.clone();
        segment_beyond[64 + 32..64 + 40]
            .copy_from_slice(&((valid.len() as u64) + 4096).to_le_bytes());
        segment_beyond[64 + 40..64 + 48]
            .copy_from_slice(&((valid.len() as u64) + 4096).to_le_bytes());
        let mut wrong_arch = valid.clone();
        let wrong_machine: u16 =
            if std::env::consts::ARCH == "aarch64" { 62 } else { 183 };
        wrong_arch[18..20].copy_from_slice(&wrong_machine.to_le_bytes());
        let mut wrong_class = valid.clone();
        wrong_class[4] = 1;
        let mut wrong_type = valid.clone();
        wrong_type[16..18].copy_from_slice(&1u16.to_le_bytes());
        for (label, bytes) in [
            ("terpotong", valid[..512 * 1024].to_vec()),
            ("header-saja", header_only),
            ("segment-melewati-eof", segment_beyond),
            ("salah-arch", wrong_arch),
            ("class-salah", wrong_class),
            ("bukan-executable", wrong_type),
        ] {
            assert!(validate_executable_elf_bytes(&bytes).is_err(),
                    "{} lolos validasi ELF", label);
            std::fs::write(&bak, &bytes).unwrap();
            assert!(resolve_rollback_expected(
                &exe, &bak, &dir.to_string_lossy(), 20128).is_err(),
                "{} diterima resolve legacy", label);
            assert!(swap_exe_bak(&exe, &bak).is_err(),
                    "{} diterima swap", label);
            assert!(rollback_exe_files(&exe, &bak, Some("0.6.0")).is_err(),
                    "{} diterima rollback file", label);
            assert!(probe_claimed_version(
                &bak, "0.6.0", &dir.to_string_lossy(), 20128).is_err(),
                "{} diterima klaim legacy", label);
            assert_eq!(std::fs::read(&exe).unwrap(), exe_bytes,
                       "exe berubah oleh bak {}", label);
        }
        // Metadata hash-cocok legacy pun tidak menyelamatkan bak rusak.
        std::fs::write(&bak, &valid[..512 * 1024]).unwrap();
        let bak_hash = sha256_file(&bak).unwrap();
        std::fs::write(dir.join("update-backup.json"), format!(
            "{{\"version\":\"0.6.0\",\"sha256\":\"{}\",\"exe\":\"x\",\"bak\":\"y\"}}",
            bak_hash)).unwrap();
        assert!(resolve_rollback_expected(
            &exe, &bak, &dir.to_string_lossy(), 20128).is_err(),
            "metadata legacy menyelamatkan ELF terpotong");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
