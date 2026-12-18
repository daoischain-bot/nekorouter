#!/usr/bin/env bash
# Regression test install.sh v0.9.0.
#
# Mock curl/wget menyajikan trio VERSION+SHA256SUMS+binary ELF aarch64
# (termasuk CDN campur, VERSION fetch gagal, oversize, hook perubahan di
# tengah unduhan). Proses server palsu adalah binary C kecil bernama
# nekorouter yang benar-benar listen di 127.0.0.1 / 0.0.0.0 / ::1 /
# [::] / dual PORT, supaya verifikasi pidfile/socket/argv install.sh
# teruji nyata. Test hanya membunuh child yang ia spawn sendiri.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# TMP di HOME dengan nama khusus, bukan /tmp/tmp.* atau di dalam repo:
# pembersih /tmp / git-clean proses lain di mesin sibuk bisa menghapus
# isi direktori test yang sedang jalan.
TMP="$(mktemp -d "$HOME/.nekorouter-install-test.XXXXXX")"
CHILDREN=()
PASS=0
PORT_NEXT=$((23000 + ($$ % 400) * 10))

cleanup() {
  for _pid in "${CHILDREN[@]:-}"; do
    [ -n "$_pid" ] && kill -TERM "$_pid" 2>/dev/null
  done
  for _pid in "${CHILDREN[@]:-}"; do
    [ -n "$_pid" ] && wait "$_pid" 2>/dev/null
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

die() {
  echo "FAIL: $1" >&2
  [ -n "${OUT:-}" ] && { echo "--- output install ---" >&2; echo "$OUT" >&2; }
  exit 1
}
ok() { PASS=$((PASS + 1)); echo "ok $PASS - $1"; }
assert_eq() { [ "$1" = "$2" ] || die "$3 (dapat '$1', mau '$2')"; }
assert_contains() {
  case "$1" in *"$2"*) ;; *) die "$3 (tidak mengandung '$2')" ;; esac
}
assert_not_contains() {
  case "$1" in *"$2"*) die "$3 (mengandung '$2')" ;; *) ;; esac
}
pid_state() { sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $1}'; }
assert_alive() {
  _st="$(pid_state "$1")"
  if [ -z "$_st" ] || [ "$_st" = "Z" ] || [ "$_st" = "X" ]; then
    die "$2 (pid $1 tidak hidup)"
  fi
}
assert_dead() {
  _i=0
  while [ "$_i" -lt 50 ]; do
    _st="$(pid_state "$1")"
    if [ -z "$_st" ] || [ "$_st" = "Z" ] || [ "$_st" = "X" ]; then return 0; fi
    sleep 0.1; _i=$((_i + 1))
  done
  die "$2 (pid $1 masih hidup)"
}
proc_start() { sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}'; }

# ---------- fake server ----------
HAVE_CC=0
if command -v cc >/dev/null 2>&1; then
  cat > "$TMP/fake.c" <<'C'
#include <arpa/inet.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
static int listen_v4(int port, unsigned int addr) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    struct sockaddr_in a;
    memset(&a, 0, sizeof(a));
    a.sin_family = AF_INET;
    a.sin_port = htons((unsigned short)port);
    a.sin_addr.s_addr = htonl(addr);
    if (bind(fd, (struct sockaddr *)&a, sizeof(a)) != 0) return -1;
    if (listen(fd, 4) != 0) return -1;
    return fd;
}
static int listen_v6(int port, int loopback) {
    int fd = socket(AF_INET6, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    int one = 1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof(one));
    setsockopt(fd, IPPROTO_IPV6, IPV6_V6ONLY, &one, sizeof(one));
    struct sockaddr_in6 a;
    memset(&a, 0, sizeof(a));
    a.sin6_family = AF_INET6;
    a.sin6_port = htons((unsigned short)port);
    a.sin6_addr = loopback ? in6addr_loopback : in6addr_any;
    if (bind(fd, (struct sockaddr *)&a, sizeof(a)) != 0) return -1;
    if (listen(fd, 4) != 0) return -1;
    return fd;
}
int main(void) {
    const char *port_s = getenv("FAKE_PORT");
    const char *ready = getenv("FAKE_READY");
    const char *mode = getenv("FAKE_ADDR");
    int port = port_s ? atoi(port_s) : 0;
    if (!mode) mode = "loopback";
    int ok = 0;
    if (strcmp(mode, "loopback") == 0) ok = listen_v4(port, INADDR_LOOPBACK) >= 0;
    else if (strcmp(mode, "any") == 0) ok = listen_v4(port, INADDR_ANY) >= 0;
    else if (strcmp(mode, "v6loop") == 0) ok = listen_v6(port, 1) >= 0;
    else if (strcmp(mode, "v6any") == 0) ok = listen_v6(port, 0) >= 0;
    else if (strcmp(mode, "dual") == 0)
        ok = listen_v4(port, INADDR_LOOPBACK) >= 0 && listen_v6(port, 1) >= 0;
    if (!ok) return 2;
    if (ready) { FILE *f = fopen(ready, "w"); if (f) fclose(f); }
    for (;;) pause();
    return 0;
}
C
  if cc -O2 -o "$TMP/fake-nekorouter" "$TMP/fake.c" 2>/dev/null; then
    HAVE_CC=1
  fi
fi
[ "$HAVE_CC" = 1 ] || echo "SKIP proses: cc tidak ada, skenario server dilewati"

# ---------- mock downloader ----------
write_mocks() {
  # write_mocks MOCKBIN
  mkdir -p "$1"
  cat > "$1/curl" <<'MOCK'
#!/usr/bin/env bash
echo "curl $*" >> "$MOCK_DIR/calls.log"
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    --max-time|--connect-timeout|--retry|--retry-delay|--max-filesize) shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
serve() {
  case "$1" in
    *healthz*)
      n=0; [ -f "$MOCK_DIR/health-count" ] && n="$(cat "$MOCK_DIR/health-count")"
      echo $((n + 1)) > "$MOCK_DIR/health-count"
      if [ -f "$MOCK_DIR/health_raw" ]; then
        cp "$MOCK_DIR/health_raw" "$out"
      elif [ -f "$MOCK_DIR/health_version" ]; then
        printf '{"ok":true,"version":"%s"}' "$(cat "$MOCK_DIR/health_version")" > "$out"
      else exit 7; fi ;;
    *SHA256SUMS.txt*) cp "$MOCK_DIR/SHA256SUMS.txt" "$out" ;;
    */VERSION*)
      [ -f "$MOCK_DIR/version_fail" ] && exit 22
      cp "$MOCK_DIR/VERSION.src" "$out" ;;
    *nekorouter-arm64*)
      # Hook perubahan di tengah unduhan (race revalidasi).
      if [ -f "$MOCK_DIR/on_binary_download" ]; then
        bash "$MOCK_DIR/on_binary_download"
      fi
      n=0; [ -f "$MOCK_DIR/count" ] && n="$(cat "$MOCK_DIR/count")"
      n=$((n + 1)); echo "$n" > "$MOCK_DIR/count"
      if [ -f "$MOCK_DIR/stale_first" ] && [ "$n" -eq 1 ]; then
        cp "$MOCK_DIR/binary-stale" "$out"
      else cp "$MOCK_DIR/binary-good" "$out"; fi ;;
    *) exit 22 ;;
  esac
}
serve "$url"
MOCK
  cat > "$1/wget" <<'MOCK'
#!/usr/bin/env bash
echo "wget $*" >> "$MOCK_DIR/calls.log"
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -O) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
# Installer wajib memakai -O - supaya head -c membatasi ukuran selama
# unduh. Output langsung ke file = tanpa batas: tandai sebagai pelanggaran.
if [ "$out" != "-" ]; then
  touch "$MOCK_DIR/wget-file-output"
fi
emit() {
  if [ "$out" = "-" ]; then cat "$1"; else cp "$1" "$out"; fi
}
case "$url" in
  *healthz*)
    n=0; [ -f "$MOCK_DIR/health-count" ] && n="$(cat "$MOCK_DIR/health-count")"
    echo $((n + 1)) > "$MOCK_DIR/health-count"
    if [ -f "$MOCK_DIR/health_raw" ]; then
      emit "$MOCK_DIR/health_raw"
    elif [ -f "$MOCK_DIR/health_version" ]; then
      if [ "$out" = "-" ]; then
        printf '{"ok":true,"version":"%s"}' "$(cat "$MOCK_DIR/health_version")"
      else
        printf '{"ok":true,"version":"%s"}' "$(cat "$MOCK_DIR/health_version")" > "$out"
      fi
    else exit 4; fi ;;
  *SHA256SUMS.txt*) emit "$MOCK_DIR/SHA256SUMS.txt" ;;
  */VERSION*)
    [ -f "$MOCK_DIR/version_fail" ] && exit 8
    emit "$MOCK_DIR/VERSION.src" ;;
  *nekorouter-arm64*)
    if [ -f "$MOCK_DIR/on_binary_download" ]; then
      bash "$MOCK_DIR/on_binary_download"
    fi
    n=0; [ -f "$MOCK_DIR/count" ] && n="$(cat "$MOCK_DIR/count")"
    n=$((n + 1)); echo "$n" > "$MOCK_DIR/count"
    if [ -f "$MOCK_DIR/stale_first" ] && [ "$n" -eq 1 ]; then
      emit "$MOCK_DIR/binary-stale"
    else emit "$MOCK_DIR/binary-good"; fi ;;
  *) exit 8 ;;
esac
MOCK
  chmod +x "$1/curl" "$1/wget"
}

# ---------- scenario scaffolding ----------
CASE=""; HOME_DIR=""; DATA=""; MOCK=""; MOCKBIN=""; PORT=""; OUT=""; RC=0
new_case() {
  CASE="$TMP/$1"
  HOME_DIR="$CASE/home"
  DATA="$CASE/data"
  MOCK="$CASE/mock"
  MOCKBIN="$CASE/mockbin"
  PORT_NEXT=$((PORT_NEXT + 7))
  PORT="$PORT_NEXT"
  mkdir -p "$HOME_DIR/nekorouter" "$DATA" "$MOCK"
  write_mocks "$MOCKBIN"
  set_target "0.9.0"
}
make_elf() {
  # make_elf OUT MARKER MACHINE ; header ELF64 LE 64 byte + marker.
  python3 - "$1" "$2" "$3" <<'PYEOF'
import sys
head = bytearray(64)
head[0:4] = b"\x7fELF"
head[4] = 2
head[5] = 1
head[6] = 1
head[16:18] = (2).to_bytes(2, "little")
head[18:20] = int(sys.argv[3]).to_bytes(2, "little")
with open(sys.argv[1], "wb") as fh:
    fh.write(head)
    fh.write(sys.argv[2].encode())
PYEOF
}
refresh_sums() {
  # sed buang awalan "\" sha256sum untuk path ber-backslash/newline.
  {
    printf '%s  nekorouter-arm64\n' \
      "$(sha256sum "$MOCK/binary-good" | cut -d' ' -f1 | sed 's/^\\//')"
    printf '%s  VERSION\n' \
      "$(sha256sum "$MOCK/VERSION.src" | cut -d' ' -f1 | sed 's/^\\//')"
  } > "$MOCK/SHA256SUMS.txt"
}
set_target() {
  make_elf "$MOCK/binary-good" "binary-baru-v$1" 183
  make_elf "$MOCK/binary-stale" "binary-basi" 183
  printf '%s\n' "$1" > "$MOCK/VERSION.src"
  refresh_sums
  rm -f "$MOCK/count" "$MOCK/health-count" "$MOCK/calls.log" \
    "$MOCK/stale_first" "$MOCK/version_fail" "$MOCK/health_version" \
    "$MOCK/health_raw" "$MOCK/on_binary_download" "$MOCK/wget-file-output"
}
run_install() {
  # Argumen ekstra adalah assignment env yang menimpa default.
  OUT="$(env HOME="$HOME_DIR" DATA_DIR="$DATA" PORT="$PORT" \
    MOCK_DIR="$MOCK" PATH="$MOCKBIN:$PATH" "$@" \
    bash "$ROOT/install.sh" 2>&1)"
  RC=$?
}
run_install_no_data() {
  OUT="$(env -u DATA_DIR HOME="$HOME_DIR" PORT="$PORT" \
    MOCK_DIR="$MOCK" PATH="$MOCKBIN:$PATH" \
    bash "$ROOT/install.sh" 2>&1)"
  RC=$?
}
WGET_PATH=""
make_wget_path() {
  # PATH tanpa curl: farm symlink tool inti + mock wget saja.
  FARM="$CASE/farm"; mkdir -p "$FARM"
  for _c in bash mkdir chmod readlink sha256sum head od tr date sed grep awk \
            cut wc mktemp rm mv cp cat sleep python3 perl dd sync ls dirname \
            timeout stat touch; do
    _p="$(command -v "$_c" 2>/dev/null)" && ln -s "$_p" "$FARM/$_c"
  done
  mkdir -p "$CASE/wgetbin"
  cp "$MOCKBIN/wget" "$CASE/wgetbin/wget"
  chmod +x "$CASE/wgetbin/wget"
  WGET_PATH="$CASE/wgetbin:$FARM"
}
assert_bin_is_target() {
  cmp -s "$(bin_path)" "$MOCK/binary-good" \
    || die "$1 (binary terpasang != binary-good ELF)"
}
bin_path() { echo "$HOME_DIR/nekorouter/nekorouter"; }
ver_path() { echo "$HOME_DIR/nekorouter/VERSION"; }
assert_metadata() {
  # assert_metadata DATA_DIR VERSION EXE BAK: update-backup.json wajib
  # file biasa (bukan symlink) mode 600, isi persis {version,sha256 isi
  # .bak,exe,bak} tanpa field lain.
  python3 - "$1/update-backup.json" "$2" "$3" "$4" <<'PYEOF' \
    || die "metadata update-backup.json salah (versi/mode/isi)"
import hashlib, json, os, stat, sys
path, version, exe, bak = sys.argv[1:5]
assert not os.path.islink(path), path
assert stat.S_IMODE(os.stat(path).st_mode) == 0o600, oct(os.stat(path).st_mode)
with open(bak, "rb") as fh:
    sha = hashlib.sha256(fh.read()).hexdigest()
with open(path) as fh:
    data = json.load(fh)
assert data == {"version": version, "sha256": sha, "exe": exe, "bak": bak}, data
PYEOF
}

LAST_PID=""
try_start_fake() {
  # try_start_fake ADDR EXE_PATH CWD PORT [ARG...] ; 1 bila bind gagal
  # (mis. IPv6 tidak tersedia di lingkungan test).
  _addr="$1"; _exe="$2"; _cwd="$3"; _port="$4"; shift 4
  _ready="$CASE/ready.$_port.$RANDOM"
  rm -f "$_ready"
  ( cd "$_cwd" && FAKE_ADDR="$_addr" FAKE_PORT="$_port" \
      FAKE_READY="$_ready" exec "$_exe" "$@" ) &
  LAST_PID=$!
  CHILDREN+=("$LAST_PID")
  _i=0
  while [ ! -f "$_ready" ] && [ "$_i" -lt 50 ]; do
    _st="$(pid_state "$LAST_PID")"
    if [ -z "$_st" ] || [ "$_st" = "Z" ] || [ "$_st" = "X" ]; then
      wait "$LAST_PID" 2>/dev/null
      return 1
    fi
    sleep 0.1; _i=$((_i + 1))
  done
  [ -f "$_ready" ] || return 1
  assert_alive "$LAST_PID" "fake server jalan"
}
start_fake() {
  # start_fake EXE_PATH CWD PORT [ARG...]
  try_start_fake loopback "$@" \
    || die "fake server tidak listen di port $3"
}
start_fake_addr() {
  # start_fake_addr ADDR EXE_PATH CWD PORT [ARG...]
  try_start_fake "$@" || die "fake server $1 tidak listen di port $4"
}
install_fake_bin() {
  cp "$TMP/fake-nekorouter" "$(bin_path)"
  chmod +x "$(bin_path)"
}
write_old_pidfile() { printf '%s %s\n' "$1" "$2" > "$DATA/server.pid"; }
write_new_pidfile() {
  # pid port data_dir exe version [start_override]
  # start_time STRING JSON, persis kontrak Rust src/cli.rs.
  _start="${6:-$(proc_start "$1")}"
  printf '{"pid":%s,"port":%s,"data_dir":"%s","exe":"%s","start_time":"%s","version":"%s"}\n' \
    "$1" "$2" "$3" "$4" "$_start" "$5" > "$DATA/server.pid"
}
SRV=""
setup_running() {
  # setup_running VERFILE_VER PIDFILE_VER HEALTH_VER [ADDR]
  # HEALTH_VER kosong = health tidak menjawab.
  install_fake_bin
  [ -n "$1" ] && printf '%s\n' "$1" > "$(ver_path)"
  start_fake_addr "${4:-loopback}" "./nekorouter" \
    "$HOME_DIR/nekorouter" "$PORT" serve
  SRV="$LAST_PID"
  write_new_pidfile "$SRV" "$PORT" "$DATA" "$(bin_path)" "$2"
  if [ -n "$3" ]; then printf '%s' "$3" > "$MOCK/health_version"; fi
}

# ---------- 1. fresh, trio retry CDN campur, symlink tmp tanaman ----------
new_case fresh
touch "$MOCK/stale_first"
# Tangkap owner lock di tengah unduhan untuk kontrak format Rust.
cat > "$MOCK/on_binary_download" <<EOF
cp "$DATA/.operation.lock/owner.json" "$MOCK/owner-captured.json"
EOF
printf 'korban' > "$CASE/victim"
ln -s "$CASE/victim" "$HOME_DIR/nekorouter/.nekorouter.tmp"
ln -s "$CASE/victim" "$HOME_DIR/nekorouter/.SHA256SUMS.tmp"
run_install
assert_eq "$RC" "0" "fresh install sukses"
assert_bin_is_target "binary baru terpasang"
assert_eq "$(cat "$(ver_path)")" "0.9.0" "VERSION pasangan terpasang"
[ ! -e "$(bin_path).bak" ] || die "fresh install tidak boleh membuat .bak"
[ ! -e "$(ver_path).bak" ] || die "fresh install tidak boleh membuat VERSION.bak"
[ ! -e "$DATA/update-backup.json" ] || die "fresh install tanpa .bak tidak boleh menulis metadata"
python3 - "$MOCK/owner-captured.json" <<'PYEOF' || die "owner lock tidak sesuai kontrak Rust"
import json, sys
owner = json.load(open(sys.argv[1]))
assert isinstance(owner["pid"], int), owner
assert isinstance(owner["start_time"], str) and owner["start_time"].isdigit(), owner
assert isinstance(owner["exe"], str) and owner["exe"].startswith("/"), owner
assert owner["op"] == "install", owner
assert isinstance(owner["token"], str) and len(owner["token"]) >= 16, owner
assert isinstance(owner["created"], int), owner
PYEOF
assert_eq "$(cat "$MOCK/count")" "2" "trio diunduh ulang sesudah CDN campur"
assert_eq "$(cat "$CASE/victim")" "korban" "symlink tmp tanaman tidak diikuti"
assert_contains "$OUT" "target: v0.9.0" "versi target dicetak"
if echo "$OUT" | grep -Eq '[0-9a-f]{64}'; then die "output membocorkan hash panjang"; fi
grep -q -- '--max-filesize' "$MOCK/calls.log" || die "curl tanpa --max-filesize"
grep -q -- '--connect-timeout' "$MOCK/calls.log" || die "curl tanpa connect timeout"
grep -q -- '--max-time' "$MOCK/calls.log" || die "curl tanpa max-time"
[ ! -e "$DATA/.operation.lock" ] || die "lock tidak dilepas sesudah sukses"
ok "fresh trio retry + symlink tmp + batas unduhan + lock lepas"

# ---------- 2. wget path (PATH tanpa curl) ----------
new_case wgetpath
make_wget_path
run_install PATH="$WGET_PATH"
assert_eq "$RC" "0" "install via wget sukses"
assert_bin_is_target "binary wget terpasang"
grep -q '^wget ' "$MOCK/calls.log" || die "wget tidak dipakai"
grep -q -- '--timeout=' "$MOCK/calls.log" || die "wget tanpa timeout"
grep -q -- '--tries=1' "$MOCK/calls.log" || die "wget tries bukan 1"
grep -q -- '-O -' "$MOCK/calls.log" || die "wget tidak memakai stdout pipeline"
[ ! -e "$MOCK/wget-file-output" ] || die "wget menulis langsung ke file tanpa batas"
if grep -q '^curl ' "$MOCK/calls.log"; then die "curl ikut dipakai di jalur wget"; fi
ok "jalur wget dengan timeout/tries"

# ---------- 3. downgrade dari VERSION file ditolak ----------
new_case downgrade
printf 'binary-lama' > "$(bin_path)"; chmod +x "$(bin_path)"
printf '0.9.1\n' > "$(ver_path)"
run_install
[ "$RC" -ne 0 ] || die "downgrade harus ditolak"
assert_contains "$OUT" "downgrade ditolak" "pesan downgrade"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary lama utuh sesudah downgrade ditolak"
assert_eq "$(cat "$(ver_path)")" "0.9.1" "VERSION lama utuh"
ok "downgrade ditolak"

# ---------- 4. VERSION samping invalid ditolak ----------
new_case badversion
printf 'binary-lama' > "$(bin_path)"
printf 'bukan-semver\n' > "$(ver_path)"
run_install
[ "$RC" -ne 0 ] || die "VERSION invalid harus ditolak"
assert_contains "$OUT" "VERSION di samping binary tidak valid" "pesan VERSION invalid"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh"
ok "VERSION samping invalid fail-closed"

# ---------- 5. binary ada, versi tidak diketahui, server mati ----------
new_case unknown
printf 'binary-lama' > "$(bin_path)"
run_install
[ "$RC" -ne 0 ] || die "versi tidak diketahui harus ditolak"
assert_contains "$OUT" "versinya tidak diketahui" "pesan versi tidak diketahui"
assert_contains "$OUT" "Jalankan dulu server lama" "instruksi jelas"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh"
ok "binary tanpa versi dan server mati ditolak dengan instruksi"

# ---------- 6. VERSION fetch gagal fail-closed ----------
new_case versionfail
touch "$MOCK/version_fail"
run_install
[ "$RC" -ne 0 ] || die "VERSION fetch gagal harus fail-closed"
assert_contains "$OUT" "trio" "pesan trio gagal"
[ ! -e "$(bin_path)" ] || die "binary tidak boleh terpasang bila VERSION gagal"
ok "VERSION fetch gagal fail-closed"

# ---------- 7. VERSION oversize ditolak ----------
new_case oversize
python3 -c 'print("0.9.0" + "x" * 200)' > "$MOCK/VERSION.src"
refresh_sums
run_install
[ "$RC" -ne 0 ] || die "VERSION oversize harus ditolak"
[ ! -e "$(bin_path)" ] || die "binary tidak boleh terpasang bila VERSION oversize"
ok "batas ukuran VERSION ditegakkan sesudah unduh"

# ---------- 8. reinstall versi sama boleh ----------
new_case sameversion
printf 'binary-lama' > "$(bin_path)"
printf '0.9.0\n' > "$(ver_path)"
run_install
assert_eq "$RC" "0" "reinstall versi sama sukses"
assert_bin_is_target "binary diganti"
assert_eq "$(cat "$(bin_path).bak")" "binary-lama" "backup .bak disimpan sesudah sukses"
assert_eq "$(cat "$(ver_path).bak")" "0.9.0" "VERSION.bak disimpan sesudah sukses"
assert_metadata "$DATA" "0.9.0" "$(bin_path)" "$(bin_path).bak"
assert_contains "$OUT" "Backup versi lama" "backup dicetak"
assert_contains "$OUT" "Rollback manual" "instruksi rollback dicetak"
ok "versi sama bukan downgrade, .bak+VERSION.bak disimpan"

# ---------- 9. PORT/DATA_DIR salah ----------
new_case badenv
run_install PORT="abc"
[ "$RC" -ne 0 ] || die "PORT abc harus ditolak"
assert_contains "$OUT" "PORT tidak valid" "pesan PORT"
run_install PORT="70000"
[ "$RC" -ne 0 ] || die "PORT 70000 harus ditolak"
run_install DATA_DIR="relatif/path"
[ "$RC" -ne 0 ] || die "DATA_DIR relatif harus ditolak"
assert_contains "$OUT" "DATA_DIR harus path absolut" "pesan DATA_DIR"
for _bad_port in "020128" "00" "0" ""; do
  run_install PORT="$_bad_port"
  [ "$RC" -ne 0 ] || die "PORT '$_bad_port' (leading zero/kosong) harus ditolak"
  assert_contains "$OUT" "PORT tidak valid" "pesan PORT leading zero"
done
run_install DATA_DIR=""
[ "$RC" -ne 0 ] || die "DATA_DIR kosong harus ditolak"
ok "validasi PORT/DATA_DIR termasuk leading zero konsisten"

# ---------- 10. lock konkuren + stale lock ----------
new_case lockcase
sleep 30 &
SLEEP_PID=$!
CHILDREN+=("$SLEEP_PID")
mkdir -p "$DATA/.operation.lock"
printf '{"pid":%s,"start_time":"%s","exe":"%s","op":"update","token":"tok-lain-1234567890","created":%s}\n' \
  "$SLEEP_PID" "$(proc_start "$SLEEP_PID")" "$(readlink "/proc/$SLEEP_PID/exe")" \
  "$(date +%s)" > "$DATA/.operation.lock/owner.json"
run_install
[ "$RC" -ne 0 ] || die "lock konkuren harus gagal"
assert_contains "$OUT" "operasi lain sedang berjalan" "pesan lock konkuren"
assert_contains "$(cat "$DATA/.operation.lock/owner.json")" "tok-lain-1234567890" "lock pemilik lain tidak disentuh"
[ ! -f "$MOCK/count" ] || die "unduhan tidak boleh mulai saat lock dipegang lain"
kill -TERM "$SLEEP_PID" 2>/dev/null; wait "$SLEEP_PID" 2>/dev/null
# Owner sekarang mati: lock stale direbut.
run_install
assert_eq "$RC" "0" "stale lock direbut dan install sukses"
[ ! -e "$DATA/.operation.lock" ] || die "lock tidak dilepas sesudah stale rebut"
ok "lock konkuren gagal jelas, stale lock direbut"

# ---------- 21. wget oversize VERSION/SHA dibatasi selama unduh ----------
new_case wgetoversize
make_wget_path
python3 -c 'import sys; sys.stdout.write("0.9.0" + "x" * 1000000)' > "$MOCK/VERSION.src"
refresh_sums
run_install PATH="$WGET_PATH"
[ "$RC" -ne 0 ] || die "VERSION oversize via wget harus ditolak"
[ ! -e "$(bin_path)" ] || die "binary tidak boleh terpasang bila VERSION oversize wget"
[ ! -e "$MOCK/wget-file-output" ] || die "wget oversize menulis langsung ke file"
grep -q -- '-O -' "$MOCK/calls.log" || die "wget oversize tanpa pipeline stdout"
new_case wgetshaoversize
make_wget_path
python3 -c 'import sys; sys.stdout.write("#" + "x" * 100000)' >> "$MOCK/SHA256SUMS.txt"
run_install PATH="$WGET_PATH"
[ "$RC" -ne 0 ] || die "SHA256SUMS oversize via wget harus ditolak"
[ ! -e "$(bin_path)" ] || die "binary tidak boleh terpasang bila SHA oversize wget"
[ ! -e "$MOCK/wget-file-output" ] || die "wget SHA oversize menulis langsung ke file"
ok "wget VERSION/SHA oversize dibatasi pipeline head selama unduh"

# ---------- 22. lock gagal tulis owner dibersihkan sendiri ----------
new_case lockwritefail
REAL_MV="$(command -v mv)"
cat > "$MOCKBIN/mv" <<MOCK
#!/usr/bin/env bash
case "\$2" in */.operation.lock/owner.json) exit 1 ;; esac
exec "$REAL_MV" "\$@"
MOCK
chmod +x "$MOCKBIN/mv"
run_install
[ "$RC" -ne 0 ] || die "gagal tulis owner lock harus gagal"
assert_contains "$OUT" "lock dibersihkan" "pesan lock dibersihkan"
[ ! -e "$DATA/.operation.lock" ] || die "lock gagal tulis owner tidak dibersihkan"
[ ! -f "$MOCK/count" ] || die "unduhan tidak boleh mulai bila owner lock gagal"
ok "lock gagal tulis owner dibersihkan sendiri"

# ---------- 23. rebut stale lock: lock segar yang terangkut dikembalikan ----------
new_case lockstaleswap
sleep 30 &
FRESH_PID=$!
CHILDREN+=("$FRESH_PID")
mkdir -p "$DATA/.operation.lock"
printf '{"pid":%s,"start_time":"12345","exe":"/bin/sleep","op":"update","token":"stale-token-12345678","created":%s}\n' \
  "999999" "$(date +%s)" > "$DATA/.operation.lock/owner.json"
REAL_MV="$(command -v mv)"
cat > "$MOCKBIN/mv" <<MOCK
#!/usr/bin/env bash
case "\$2" in
  *.operation.lock.stale.*)
    if [ ! -f "$CASE/swapped" ]; then
      touch "$CASE/swapped"
      "$REAL_MV" "\$1" "$CASE/saved-stale"
      mkdir -p "\$1"
      printf '{"pid":%s,"start_time":"%s","exe":"%s","op":"update","token":"fresh-token-12345678","created":%s}\n' \
        "$FRESH_PID" "$(proc_start "$FRESH_PID")" "$(readlink "/proc/$FRESH_PID/exe")" \
        "$(date +%s)" > "\$1/owner.json"
    fi
    ;;
esac
exec "$REAL_MV" "\$@"
MOCK
chmod +x "$MOCKBIN/mv"
run_install
[ "$RC" -ne 0 ] || die "lock segar hasil swap harus membuat install menunggu/gagal"
assert_contains "$OUT" "operasi lain sedang berjalan" "lock segar dikenali sesudah dikembalikan"
assert_contains "$(cat "$DATA/.operation.lock/owner.json")" "fresh-token-12345678" \
  "lock segar dikembalikan utuh, tidak dihapus"
assert_alive "$FRESH_PID" "pemilik lock segar tidak disentuh"
[ ! -f "$MOCK/count" ] || die "unduhan tidak boleh mulai saat lock segar"
kill -TERM "$FRESH_PID" 2>/dev/null; wait "$FRESH_PID" 2>/dev/null
ok "rebut stale verifikasi token+pid+start, lock segar dikembalikan"

# ---------- 24. drop lock: lock segar yang terangkut dikembalikan ----------
new_case lockdropswap
sleep 30 &
FRESH_PID=$!
CHILDREN+=("$FRESH_PID")
REAL_MV="$(command -v mv)"
cat > "$MOCKBIN/mv" <<MOCK
#!/usr/bin/env bash
case "\$2" in
  *.operation.lock.release.*)
    if [ ! -f "$CASE/swapped" ]; then
      touch "$CASE/swapped"
      "$REAL_MV" "\$1" "$CASE/saved-ours"
      mkdir -p "\$1"
      printf '{"pid":%s,"start_time":"%s","exe":"%s","op":"update","token":"fresh-token-12345678","created":%s}\n' \
        "$FRESH_PID" "$(proc_start "$FRESH_PID")" "$(readlink "/proc/$FRESH_PID/exe")" \
        "$(date +%s)" > "\$1/owner.json"
    fi
    ;;
esac
exec "$REAL_MV" "\$@"
MOCK
chmod +x "$MOCKBIN/mv"
run_install
assert_eq "$RC" "0" "install sukses walau drop lock race"
assert_bin_is_target "binary terpasang saat drop lock race"
assert_contains "$(cat "$DATA/.operation.lock/owner.json")" "fresh-token-12345678" \
  "drop lock mengembalikan lock segar utuh"
assert_alive "$FRESH_PID" "pemilik lock segar drop tidak disentuh"
kill -TERM "$FRESH_PID" 2>/dev/null; wait "$FRESH_PID" 2>/dev/null
ok "drop lock TOCTOU rename+verifikasi, lock segar dikembalikan"

# ---------- 25. lock owner tak terbaca muda/tua, start angka, exe mismatch ----------
new_case lockyoung
mkdir -p "$DATA/.operation.lock"
run_install
[ "$RC" -ne 0 ] || die "lock tanpa owner yang muda harus ditolak"
assert_contains "$OUT" "owner tidak terbaca" "pesan lock muda"
[ -d "$DATA/.operation.lock" ] || die "lock muda tidak boleh direbut"
new_case lockold
mkdir -p "$DATA/.operation.lock"
touch -d '2 minutes ago' "$DATA/.operation.lock"
run_install
assert_eq "$RC" "0" "lock tanpa owner yang tua direbut"
new_case locknumeric
sleep 30 &
SLEEP_PID=$!
CHILDREN+=("$SLEEP_PID")
mkdir -p "$DATA/.operation.lock"
printf '{"pid":%s,"start_time":%s,"exe":"%s","op":"update","token":"numeric-token-123456","created":%s}\n' \
  "$SLEEP_PID" "$(proc_start "$SLEEP_PID")" "$(readlink "/proc/$SLEEP_PID/exe")" \
  "$(date +%s)" > "$DATA/.operation.lock/owner.json"
run_install
[ "$RC" -ne 0 ] || die "start_time angka (bukan kontrak Rust) lock muda harus ditolak"
touch -d '2 minutes ago' "$DATA/.operation.lock"
run_install
assert_eq "$RC" "0" "lock start_time angka yang tua direbut sebagai tak terbaca"
assert_alive "$SLEEP_PID" "pemilik lock numeric tidak dibunuh"
new_case lockexemismatch
mkdir -p "$DATA/.operation.lock"
printf '{"pid":%s,"start_time":"%s","exe":"/bin/false","op":"update","token":"mismatch-token-12345","created":%s}\n' \
  "$SLEEP_PID" "$(proc_start "$SLEEP_PID")" "$(date +%s)" > "$DATA/.operation.lock/owner.json"
run_install
assert_eq "$RC" "0" "lock exe mismatch (PID reuse) direbut"
assert_alive "$SLEEP_PID" "proses exe mismatch tidak dibunuh"
kill -TERM "$SLEEP_PID" 2>/dev/null; wait "$SLEEP_PID" 2>/dev/null
ok "lock tak terbaca muda/tua, start_time angka, exe mismatch"

# ---------- 26. semver exact: prerelease/build ditolak ----------
new_case semverexact
set_target "0.9.0-rc.1"
run_install
[ "$RC" -ne 0 ] || die "target prerelease harus ditolak"
[ ! -e "$(bin_path)" ] || die "binary prerelease tidak boleh terpasang"
set_target "0.9.0+build"
run_install
[ "$RC" -ne 0 ] || die "target build metadata harus ditolak"
[ ! -e "$(bin_path)" ] || die "binary build metadata tidak boleh terpasang"
new_case semverold
printf 'binary-lama' > "$(bin_path)"
printf '0.9.0-rc.1\n' > "$(ver_path)"
run_install
[ "$RC" -ne 0 ] || die "VERSION file prerelease harus ditolak"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh semver prerelease"
ok "semver exact tanpa prerelease/build di target dan VERSION file"

# ---------- 27. ELF aarch64 wajib sebelum replace ----------
new_case elfwrong
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
make_elf "$MOCK/binary-good" "binary-x86" 62
refresh_sums
run_install
[ "$RC" -ne 0 ] || die "ELF x86_64 harus ditolak"
assert_contains "$OUT" "bukan ELF64 aarch64" "pesan ELF salah arch"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh ELF salah"
printf 'bukan-elf-sama-sekali-0123456789-0123456789-0123456789-0123456789-0123456789' \
  > "$MOCK/binary-good"
refresh_sums
run_install
[ "$RC" -ne 0 ] || die "binary teks harus ditolak sebagai bukan ELF"
make_elf "$MOCK/binary-good" "pendek" 183
python3 -c 'import sys; d=open(sys.argv[1],"rb").read(20); open(sys.argv[1],"wb").write(d)' \
  "$MOCK/binary-good"
refresh_sums
run_install
[ "$RC" -ne 0 ] || die "ELF terpotong harus ditolak"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh semua ELF invalid"
[ ! -e "$(bin_path).bak" ] || die ".bak tidak boleh dibuat bila ELF invalid"
ok "ELF aarch64 machine 183 diverifikasi sebelum replace"

# ---------- 28. .bak symlink ditolak, persist backup gagal menjaga backup ----------
new_case baksymlink
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
printf 'korban' > "$CASE/victim"
ln -s "$CASE/victim" "$(bin_path).bak"
run_install
[ "$RC" -ne 0 ] || die ".bak symlink harus ditolak"
assert_contains "$OUT" "bukan file biasa" "pesan .bak symlink"
assert_eq "$(cat "$CASE/victim")" "korban" "target symlink .bak tidak ditimpa"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh .bak symlink"
new_case bakpersistfail
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
REAL_MV="$(command -v mv)"
cat > "$MOCKBIN/mv" <<MOCK
#!/usr/bin/env bash
if [ "\$2" = "$(bin_path).bak" ]; then exit 1; fi
exec "$REAL_MV" "\$@"
MOCK
chmod +x "$MOCKBIN/mv"
run_install
[ "$RC" -ne 0 ] || die "persist .bak gagal harus dilaporkan"
assert_contains "$OUT" "backup ada di" "jalur backup sementara dicetak"
assert_bin_is_target "binary baru terpasang walau persist .bak gagal"
assert_eq "$(cat "$(ver_path)")" "0.9.0" "VERSION baru terpasang persist gagal"
_found=0
for _f in "$HOME_DIR/nekorouter"/.nekorouter.backup.*; do
  [ -f "$_f" ] && [ "$(cat "$_f")" = "binary-lama" ] && _found=1
done
[ "$_found" = 1 ] || die "backup sementara hilang sesudah persist .bak gagal"
ok ".bak symlink ditolak; persist gagal menjaga backup sementara"

# ---------- 29. lantai maksimum pidfile basi ----------
new_case stalefloor
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
# Pid yang pasti mati; jangan spawn+kill sleep di tengah case.
write_new_pidfile "999999" "$PORT" "$DATA" "$(bin_path)" "0.9.1" "12345"
run_install
[ "$RC" -ne 0 ] || die "pidfile basi 0.9.1 harus menaikkan lantai downgrade"
assert_contains "$OUT" "lantai versi v0.9.1" "lantai maksimum pidfile dicetak"
assert_contains "$OUT" "downgrade ditolak" "downgrade pidfile basi ditolak"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh lantai pidfile"
ok "lantai downgrade maksimum termasuk pidfile basi"

if [ "$HAVE_CC" = 1 ]; then

# ---------- 11. server lama 0.6.0 no-arg, pidfile lama, DATA_DIR default ----------
new_case jack
DATA="$HOME_DIR/.nekorouter"; mkdir -p "$DATA"
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" "$PORT"
printf '0.6.0' > "$MOCK/health_version"
run_install_no_data
assert_eq "$RC" "0" "transisi server 0.6.0 no-arg sukses"
assert_dead "$SRV" "server lama no-arg dihentikan"
assert_contains "$OUT" "Versi lama: v0.6.0" "versi lama dari health dicetak"
assert_contains "$OUT" "sudah berhenti" "server berhenti dicetak jelas"
assert_contains "$OUT" "tidak auto-start" "tidak auto-start dicetak"
assert_eq "$(cat "$(ver_path)")" "0.9.0" "VERSION baru terpasang"
assert_bin_is_target "binary baru terpasang"
assert_eq "$(cat "$(ver_path).bak")" "0.6.0" "VERSION.bak dari health server lama"
[ -f "$(bin_path).bak" ] || die ".bak server lama tidak disimpan"
# Metadata mode 600 isi benar supaya rollback dashboard mengenal .bak
# legacy 0.6.0 dari hash tanpa probe binary backup.
assert_metadata "$DATA" "0.6.0" "$(bin_path)" "$(bin_path).bak"
ok "server lama no-arg pidfile lama terdeteksi dan dihentikan"

# ---------- 12. server serve, pidfile JSON baru ----------
new_case servenew
install_fake_bin
printf '0.8.0\n' > "$(ver_path)"
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT" serve
SRV="$LAST_PID"
write_new_pidfile "$SRV" "$PORT" "$DATA" "$(bin_path)" "0.8.0"
printf '0.8.0' > "$MOCK/health_version"
run_install
assert_eq "$RC" "0" "server serve pidfile JSON sukses"
assert_dead "$SRV" "server serve dihentikan"
assert_eq "$(cat "$(ver_path)")" "0.9.0" "VERSION naik"
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak versi lama"
[ -f "$(bin_path).bak" ] || die ".bak tidak disimpan"
ok "server serve pidfile JSON terdeteksi"

# ---------- 13. proses mirip tidak terbunuh ----------
new_case similar
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
start_fake "$CASE/other/nekorouter" "$CASE/other" $((PORT + 1)) serve-extra
SIMILAR="$LAST_PID"
bash -c 'exec -a "$1 serve" sleep 30' _ "$(bin_path)" &
TEXTY="$!"
CHILDREN+=("$TEXTY")
run_install
assert_eq "$RC" "0" "install jalan walau proses mirip ada"
assert_alive "$SIMILAR" "proses argumen mirip tidak terbunuh"
assert_alive "$TEXTY" "proses argv0 teks mirip tidak terbunuh"
ok "proses lain argumen mirip tidak terbunuh"

# ---------- 14. foreign listener tanpa pidfile ----------
new_case foreign
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
start_fake "$CASE/other/nekorouter" "$CASE/other" "$PORT"
FOREIGN="$LAST_PID"
printf '0.8.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "foreign listener harus ditolak"
assert_contains "$OUT" "listener asing" "pesan foreign listener"
assert_alive "$FOREIGN" "foreign listener tidak terbunuh"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary utuh"
[ ! -f "$MOCK/health-count" ] || die "health tidak boleh dibaca sebelum identitas terverifikasi"
ok "foreign listener tidak terbunuh, health tidak dibaca"

# ---------- 15. pidfile PORT salah ----------
new_case portmismatch
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" $((PORT + 9))
printf '0.6.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "PORT pidfile salah harus ditolak"
assert_contains "$OUT" "tidak sama PORT" "pesan PORT mismatch"
assert_alive "$SRV" "server PORT mismatch tidak terbunuh"
[ ! -f "$MOCK/health-count" ] || die "health tidak boleh dibaca saat PORT mismatch"
ok "PORT salah tidak membunuh"

# ---------- 16. pidfile DATA_DIR salah ----------
new_case datamismatch
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT" serve
SRV="$LAST_PID"
write_new_pidfile "$SRV" "$PORT" "$CASE/data-lain" "$(bin_path)" "0.8.0"
printf '0.8.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "DATA_DIR pidfile salah harus ditolak"
assert_contains "$OUT" "data_dir tidak sama DATA_DIR" "pesan DATA_DIR mismatch"
assert_alive "$SRV" "server DATA_DIR mismatch tidak terbunuh"
ok "DATA_DIR salah tidak membunuh"

# ---------- 17. PID reuse: start_time mismatch ----------
new_case pidreuse
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_new_pidfile "$SRV" "$PORT" "$DATA" "$(bin_path)" "0.8.0" \
  $(( $(proc_start "$SRV") + 999 ))
printf '0.8.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "start_time mismatch harus ditolak"
assert_contains "$OUT" "start_time tidak cocok" "pesan PID reuse"
assert_alive "$SRV" "proses PID reuse tidak terbunuh"
ok "PID reuse tidak terbunuh"

# ---------- 18. downgrade server jalan: tidak dihentikan ----------
new_case downgraderunning
install_fake_bin
printf '0.9.1\n' > "$(ver_path)"
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" "$PORT"
printf '0.9.1' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "downgrade server jalan harus ditolak"
assert_contains "$OUT" "downgrade ditolak" "pesan downgrade jalan"
assert_alive "$SRV" "server tidak dihentikan untuk downgrade"
ok "downgrade tidak menghentikan server"

# ---------- 19. backup gagal: server tetap jalan ----------
new_case backupfail
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" "$PORT"
printf '0.6.0' > "$MOCK/health_version"
REAL_CP="$(command -v cp)"
cat > "$MOCKBIN/cp" <<MOCK
#!/usr/bin/env bash
for last; do :; done
case "\$last" in *.backup.*) exit 1 ;; esac
exec "$REAL_CP" "\$@"
MOCK
chmod +x "$MOCKBIN/cp"
OLD_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "backup gagal harus membatalkan install"
assert_contains "$OUT" "backup binary lama gagal" "pesan backup gagal"
assert_alive "$SRV" "server tetap jalan bila backup gagal"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$OLD_SHA" "binary lama utuh"
ok "kegagalan backup sebelum stop aman"

# ---------- 20. rename gagal sesudah stop: backup dipulihkan ----------
new_case renamefail
install_fake_bin
start_fake "./nekorouter" "$HOME_DIR/nekorouter" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" "$PORT"
printf '0.6.0' > "$MOCK/health_version"
REAL_MV="$(command -v mv)"
cat > "$MOCKBIN/mv" <<MOCK
#!/usr/bin/env bash
for last; do :; done
if [ "\$last" = "$(bin_path)" ] && [ ! -f "$CASE/mv-failed" ]; then
  touch "$CASE/mv-failed"
  exit 1
fi
exec "$REAL_MV" "\$@"
MOCK
chmod +x "$MOCKBIN/mv"
OLD_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "rename gagal harus dilaporkan gagal"
assert_dead "$SRV" "server sudah berhenti saat rename gagal"
assert_contains "$OUT" "binary lama dipulihkan" "pesan pemulihan"
assert_contains "$OUT" "Jalankan lagi versi lama" "instruksi start versi lama"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$OLD_SHA" "binary lama dipulihkan utuh"
[ ! -e "$(ver_path)" ] || die "VERSION tidak boleh tertinggal sesudah pemulihan"
[ ! -e "$(bin_path).bak" ] || die ".bak tidak boleh dibuat bila replace gagal"
if ls "$HOME_DIR/nekorouter"/.nekorouter.backup.* >/dev/null 2>&1; then
  die "backup sementara tertinggal sesudah pemulihan"
fi
ok "rename gagal sesudah stop memulihkan backup"


# ---------- 30. health tidak terbaca saat server jalan: fail-closed ----------
new_case healthfail
setup_running "0.8.0" "0.8.0" ""
OLD_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "health tidak terbaca harus fail-closed walau pidfile+VERSION sepakat"
assert_contains "$OUT" "health tidak terbaca" "pesan health fail-closed"
assert_alive "$SRV" "server health gagal tidak dibunuh"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$OLD_SHA" "binary utuh health gagal"
[ ! -f "$MOCK/count" ] || die "unduhan tidak boleh mulai bila health gagal"
ok "server jalan health tidak terbaca fail-closed"

# ---------- 31. lantai maksimum pidfile/VERSION/health ----------
new_case floorpidfile
setup_running "0.8.0" "0.9.1" "0.8.0"
run_install
[ "$RC" -ne 0 ] || die "pidfile tertinggi harus jadi lantai"
assert_contains "$OUT" "lantai versi v0.9.1" "lantai pidfile"
assert_alive "$SRV" "server lantai pidfile tidak dihentikan"
new_case floorverfile
setup_running "0.9.1" "0.8.0" "0.8.0"
run_install
[ "$RC" -ne 0 ] || die "VERSION file tertinggi harus jadi lantai"
assert_contains "$OUT" "lantai versi v0.9.1" "lantai VERSION file"
assert_alive "$SRV" "server lantai VERSION tidak dihentikan"
new_case floorhealth
setup_running "0.8.0" "0.8.0" "0.9.1"
run_install
[ "$RC" -ne 0 ] || die "health tertinggi harus jadi lantai"
assert_contains "$OUT" "lantai versi v0.9.1" "lantai health"
assert_alive "$SRV" "server lantai health tidak dihentikan"
new_case floorequal
setup_running "0.8.0" "0.9.0" "0.8.5"
run_install
assert_eq "$RC" "0" "target sama lantai maksimum boleh"
assert_dead "$SRV" "server lantai sama dihentikan"
# VERSION.bak/metadata terikat binary disk (VERSION file 0.8.0), bukan
# health proses 0.8.5, walau lantai maksimumnya dari pidfile 0.9.0.
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak dari VERSION disk, bukan health"
assert_metadata "$DATA" "0.8.0" "$(bin_path)" "$(bin_path).bak"
ok "lantai downgrade maksimum pidfile/VERSION/health"

# ---------- 32. revalidasi: pidfile berubah di tengah unduhan ----------
new_case revalstart
setup_running "0.8.0" "0.8.0" "0.8.0"
cat > "$MOCK/on_binary_download" <<EOF
printf '{"pid":%s,"port":%s,"data_dir":"%s","exe":"%s","start_time":"%s","version":"0.8.0"}\n' \
  "$SRV" "$PORT" "$DATA" "$(bin_path)" "$(( $(proc_start "$SRV") + 999 ))" \
  > "$DATA/server.pid"
EOF
OLD_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "start_time berubah sesudah unduhan harus gagal"
assert_contains "$OUT" "berubah sesudah unduhan" "pesan revalidasi start"
assert_alive "$SRV" "server start berubah tidak dibunuh"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$OLD_SHA" "binary utuh revalidasi"
for _field in port data exe version; do
  new_case "reval$_field"
  setup_running "0.8.0" "0.8.0" "0.8.0"
  case "$_field" in
    port) _hook="printf '{\"pid\":%s,\"port\":%s,\"data_dir\":\"%s\",\"exe\":\"%s\",\"start_time\":\"%s\",\"version\":\"0.8.0\"}\\n' \"$SRV\" \"$((PORT + 9))\" \"$DATA\" \"$(bin_path)\" \"$(proc_start "$SRV")\" > \"$DATA/server.pid\"" ;;
    data) _hook="printf '{\"pid\":%s,\"port\":%s,\"data_dir\":\"%s\",\"exe\":\"%s\",\"start_time\":\"%s\",\"version\":\"0.8.0\"}\\n' \"$SRV\" \"$PORT\" \"$CASE/data-lain\" \"$(bin_path)\" \"$(proc_start "$SRV")\" > \"$DATA/server.pid\"" ;;
    exe) _hook="printf '{\"pid\":%s,\"port\":%s,\"data_dir\":\"%s\",\"exe\":\"%s\",\"start_time\":\"%s\",\"version\":\"0.8.0\"}\\n' \"$SRV\" \"$PORT\" \"$DATA\" \"$CASE/other/nekorouter\" \"$(proc_start "$SRV")\" > \"$DATA/server.pid\"" ;;
    version) _hook="printf '{\"pid\":%s,\"port\":%s,\"data_dir\":\"%s\",\"exe\":\"%s\",\"start_time\":\"%s\",\"version\":\"0.8.1\"}\\n' \"$SRV\" \"$PORT\" \"$DATA\" \"$(bin_path)\" \"$(proc_start "$SRV")\" > \"$DATA/server.pid\"" ;;
  esac
  printf '%s\n' "$_hook" > "$MOCK/on_binary_download"
  run_install
  [ "$RC" -ne 0 ] || die "pidfile $_field berubah sesudah unduhan harus gagal"
  assert_alive "$SRV" "server pidfile $_field berubah tidak dibunuh"
done
ok "revalidasi pid/start/port/data/exe/version sesudah unduhan"

# ---------- 33. revalidasi: server baru menggantikan server lama ----------
new_case revalnewserver
setup_running "0.8.0" "0.8.0" "0.8.0"
cat > "$MOCK/on_binary_download" <<EOF
kill -TERM $SRV
sleep 0.5
FAKE_ADDR=loopback FAKE_PORT=$PORT FAKE_READY="$CASE/ready-new" \\
  nohup "$(bin_path)" serve >"$CASE/newserver.log" 2>&1 &
echo \$! > "$MOCK/newpid"
sleep 0.5
_newpid="\$(cat "$MOCK/newpid")"
_newstart="\$(sed 's/^.*) //' "/proc/\$_newpid/stat" | awk '{print \$20}')"
printf '{"pid":%s,"port":%s,"data_dir":"%s","exe":"%s","start_time":"%s","version":"0.8.0"}\n' \\
  "\$_newpid" "$PORT" "$DATA" "$(bin_path)" "\$_newstart" > "$DATA/server.pid"
EOF
OLD_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "server baru sesudah unduhan harus gagal, bukan dibunuh"
assert_contains "$OUT" "berubah sesudah unduhan" "pesan server baru"
NEW_PID="$(cat "$MOCK/newpid")"
CHILDREN+=("$NEW_PID")
assert_alive "$NEW_PID" "server baru tidak dibunuh"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$OLD_SHA" "binary utuh server baru"
ok "revalidasi server baru/PID reuse tidak dibunuh"

# ---------- 34. revalidasi: health/VERSION berubah, listener baru ----------
new_case revalhealth
setup_running "0.8.0" "0.8.0" "0.8.0"
printf 'printf "0.9.1" > "%s/health_version"\n' "$MOCK" > "$MOCK/on_binary_download"
run_install
[ "$RC" -ne 0 ] || die "health berubah sesudah unduhan harus gagal"
assert_contains "$OUT" "health server berubah" "pesan health berubah"
assert_alive "$SRV" "server health berubah tidak dibunuh"
new_case revalverfile
setup_running "0.8.0" "0.8.0" "0.8.0"
printf 'printf "0.9.1\\n" > "%s"\n' "$(ver_path)" > "$MOCK/on_binary_download"
run_install
[ "$RC" -ne 0 ] || die "VERSION file berubah sesudah unduhan harus gagal"
assert_contains "$OUT" "file VERSION berubah" "pesan VERSION berubah"
assert_alive "$SRV" "server VERSION berubah tidak dibunuh"
new_case revalforeign
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
cat > "$MOCK/on_binary_download" <<EOF
FAKE_ADDR=loopback FAKE_PORT=$PORT FAKE_READY="$CASE/ready-foreign" \\
  nohup "$CASE/other/nekorouter" >"$CASE/foreign.log" 2>&1 &
echo \$! > "$MOCK/newpid"
sleep 0.5
EOF
run_install
[ "$RC" -ne 0 ] || die "listener asing muncul sesudah unduhan harus gagal"
assert_contains "$OUT" "baru muncul sesudah unduhan" "pesan listener baru"
NEW_PID="$(cat "$MOCK/newpid")"
CHILDREN+=("$NEW_PID")
assert_alive "$NEW_PID" "listener baru tidak dibunuh"
[ ! -e "$(bin_path)" ] || die "binary tidak boleh terpasang di atas listener baru"
ok "revalidasi health/VERSION/listener baru sesudah unduhan"

# ---------- 35. listener wildcard dan semua listener milik pid ----------
new_case foreignany
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
start_fake_addr any "$CASE/other/nekorouter" "$CASE/other" "$PORT"
FOREIGN="$LAST_PID"
run_install
[ "$RC" -ne 0 ] || die "foreign listener 0.0.0.0 harus terdeteksi"
assert_contains "$OUT" "listener asing" "pesan foreign wildcard"
assert_alive "$FOREIGN" "foreign wildcard tidak terbunuh"
new_case serverany
setup_running "0.8.0" "0.8.0" "0.8.0" any
run_install
assert_eq "$RC" "0" "server wildcard 0.0.0.0 terverifikasi sukses"
assert_dead "$SRV" "server wildcard dihentikan"
new_case foreignv6
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
if try_start_fake v6loop "$CASE/other/nekorouter" "$CASE/other" "$PORT"; then
  FOREIGN="$LAST_PID"
  run_install
  [ "$RC" -ne 0 ] || die "foreign listener ::1 harus terdeteksi"
  assert_alive "$FOREIGN" "foreign ::1 tidak terbunuh"
  kill -TERM "$FOREIGN" 2>/dev/null; wait "$FOREIGN" 2>/dev/null
  if try_start_fake v6any "$CASE/other/nekorouter" "$CASE/other" "$PORT"; then
    FOREIGN="$LAST_PID"
    run_install
    [ "$RC" -ne 0 ] || die "foreign listener [::] harus terdeteksi"
    assert_alive "$FOREIGN" "foreign [::] tidak terbunuh"
    kill -TERM "$FOREIGN" 2>/dev/null; wait "$FOREIGN" 2>/dev/null
  fi
  # Server v4 + foreign v6 port sama: tidak semua listener milik pid.
  new_case mixedlisteners
  setup_running "0.8.0" "0.8.0" "0.8.0" loopback
  mkdir -p "$CASE/other"
  cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
  chmod +x "$CASE/other/nekorouter"
  if try_start_fake v6loop "$CASE/other/nekorouter" "$CASE/other" "$PORT"; then
    FOREIGN="$LAST_PID"
    run_install
    [ "$RC" -ne 0 ] || die "listener campuran asing harus ditolak"
    assert_contains "$OUT" "tidak semuanya milik" "pesan semua listener"
    assert_alive "$SRV" "server campuran tidak dibunuh"
    assert_alive "$FOREIGN" "foreign campuran tidak dibunuh"
    [ ! -f "$MOCK/health-count" ] || die "health tidak boleh dibaca bila listener campuran"
  fi
  # Server dual v4+v6: semua listener milik pid, sukses.
  new_case serverdual
  install_fake_bin
  printf '0.8.0\n' > "$(ver_path)"
  if try_start_fake dual "./nekorouter" "$HOME_DIR/nekorouter" "$PORT" serve; then
    SRV="$LAST_PID"
    write_new_pidfile "$SRV" "$PORT" "$DATA" "$(bin_path)" "0.8.0"
    printf '0.8.0' > "$MOCK/health_version"
    run_install
    assert_eq "$RC" "0" "server dual v4+v6 semua listener milik pid sukses"
    assert_dead "$SRV" "server dual dihentikan"
  fi
else
  echo "SKIP IPv6: bind ::1 tidak tersedia"
fi
ok "listener wildcard 0.0.0.0/::1/[::] dan semua listener milik pid"

# ---------- 36. server exe di luar folder install ditolak ----------
new_case outsideexe
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
start_fake "$CASE/other/nekorouter" "$CASE/other" "$PORT" serve
SRV="$LAST_PID"
write_new_pidfile "$SRV" "$PORT" "$DATA" "$CASE/other/nekorouter" "0.8.0"
printf '0.8.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "server exe luar folder install harus ditolak"
assert_contains "$OUT" "di luar folder install" "pesan exe luar"
assert_contains "$OUT" "Stop server itu manual" "instruksi exe luar"
assert_alive "$SRV" "server exe luar tidak dibunuh"
assert_eq "$(cat "$(bin_path)")" "binary-lama" "binary folder install utuh exe luar"
[ ! -f "$MOCK/health-count" ] || die "health tidak boleh dibaca untuk exe luar"
new_case outsidelegacy
printf 'binary-lama' > "$(bin_path)"
mkdir -p "$CASE/other"
cp "$TMP/fake-nekorouter" "$CASE/other/nekorouter"
chmod +x "$CASE/other/nekorouter"
start_fake "$CASE/other/nekorouter" "$CASE/other" "$PORT"
SRV="$LAST_PID"
write_old_pidfile "$SRV" "$PORT"
printf '0.6.0' > "$MOCK/health_version"
run_install
[ "$RC" -ne 0 ] || die "server legacy exe luar harus ditolak"
assert_contains "$OUT" "di luar folder install" "pesan exe luar legacy"
assert_alive "$SRV" "server legacy exe luar tidak dibunuh"
ok "server exe di luar folder install ditolak dengan instruksi"

# ---------- 37. semver pidfile/health exact, wget health oversize ----------
new_case pidfilesemver
setup_running "0.8.0" "0.8.0-rc.1" "0.8.0"
run_install
[ "$RC" -ne 0 ] || die "pidfile version prerelease harus ditolak"
assert_alive "$SRV" "server pidfile prerelease tidak dibunuh"
[ ! -f "$MOCK/health-count" ] || die "health tidak boleh dibaca pidfile prerelease"
new_case healthsemver
setup_running "0.8.0" "0.8.0" "0.8.0+build"
run_install
[ "$RC" -ne 0 ] || die "health version build metadata harus ditolak"
assert_contains "$OUT" "health tidak terbaca" "pesan health semver"
assert_alive "$SRV" "server health semver tidak dibunuh"
new_case wgethealthoversize
setup_running "0.8.0" "0.8.0" ""
python3 -c 'import sys; sys.stdout.write("{\"ok\":true,\"version\":\"0.8.0\",\"pad\":\"" + "x" * 100000 + "\"}")' \
  > "$MOCK/health_raw"
make_wget_path
run_install PATH="$WGET_PATH"
[ "$RC" -ne 0 ] || die "health oversize via wget harus fail-closed"
assert_contains "$OUT" "health tidak terbaca" "pesan health oversize wget"
assert_alive "$SRV" "server health oversize tidak dibunuh"
[ ! -e "$MOCK/wget-file-output" ] || die "wget health menulis langsung ke file"
ok "semver exact pidfile/health dan cap health wget"

# ---------- 38. VERSION disk 0.9.0, proses health 0.8.0, target 0.9.0 ----------
new_case disk09health08
setup_running "0.9.0" "0.8.0" "0.8.0"
# Binary disk diganti sesudah proses 0.8.0 jalan: isi disk beda hash dari
# exe proses, VERSION disk 0.9.0 otoritas versi .bak dan lantai.
cp "$TMP/fake-nekorouter" "$CASE/disk-0.9.0"
printf 'disk-0.9.0' >> "$CASE/disk-0.9.0"
chmod +x "$CASE/disk-0.9.0"
mv "$CASE/disk-0.9.0" "$(bin_path)"
DISK_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
assert_eq "$RC" "0" "target sama VERSION disk 0.9.0 bukan downgrade walau health 0.8.0"
assert_dead "$SRV" "server proses 0.8.0 dihentikan"
assert_eq "$(cat "$(ver_path)")" "0.9.0" "VERSION target terpasang"
assert_eq "$(cat "$(ver_path).bak")" "0.9.0" "VERSION.bak versi disk 0.9.0, bukan health 0.8.0"
assert_eq "$(sha256sum "$(bin_path).bak" | cut -d' ' -f1)" "$DISK_SHA" \
  ".bak persis isi binary disk"
assert_metadata "$DATA" "0.9.0" "$(bin_path)" "$(bin_path).bak"
assert_contains "$OUT" "Backup versi lama v0.9.0" "backup disk dicetak v0.9.0"
ok "VERSION.bak+metadata terikat VERSION disk, bukan health proses"

# ---------- 39. VERSION hilang, hash disk beda proses: tolak ----------
new_case noversiondiskdiff
setup_running "" "0.8.0" "0.8.0"
cp "$TMP/fake-nekorouter" "$CASE/disk-lain"
printf 'disk-lain' >> "$CASE/disk-lain"
chmod +x "$CASE/disk-lain"
mv "$CASE/disk-lain" "$(bin_path)"
DISK_SHA="$(sha256sum "$(bin_path)" | cut -d' ' -f1)"
run_install
[ "$RC" -ne 0 ] || die "VERSION hilang + hash disk beda proses harus ditolak"
assert_contains "$OUT" "binary di disk berbeda dari proses" "pesan hash disk beda"
assert_contains "$OUT" "tidak bisa dibuktikan" "pesan versi backup tak terbukti"
assert_contains "$OUT" "tulis versi binary di disk yang benar" "instruksi VERSION disk"
assert_alive "$SRV" "server tidak dibunuh saat hash disk beda"
assert_eq "$(sha256sum "$(bin_path)" | cut -d' ' -f1)" "$DISK_SHA" "binary disk utuh"
[ ! -e "$(ver_path)" ] || die "VERSION tidak boleh dibuat saat ditolak"
[ ! -e "$(bin_path).bak" ] || die ".bak tidak boleh dibuat saat ditolak"
[ ! -e "$(ver_path).bak" ] || die "VERSION.bak tidak boleh dibuat saat ditolak"
[ ! -e "$DATA/update-backup.json" ] || die "metadata tidak boleh dibuat saat ditolak"
[ ! -f "$MOCK/count" ] || die "unduhan tidak boleh mulai sebelum bukti hash disk"
ok "VERSION hilang hash disk beda proses fail-closed, server hidup"

fi

# ---------- 40. metadata gagal = peringatan; symlink tujuan aman ----------
new_case metadatafail
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
mkdir -p "$DATA/update-backup.json"
run_install
assert_eq "$RC" "0" "metadata gagal install tetap sukses"
assert_contains "$OUT" "PERINGATAN: metadata rollback" "peringatan metadata gagal"
assert_contains "$OUT" "tetap sukses" "install tetap sukses dicetak"
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak tetap ada metadata gagal"
assert_eq "$(cat "$(bin_path).bak")" "binary-lama" ".bak tetap ada metadata gagal"
[ -d "$DATA/update-backup.json" ] || die "direktori metadata tanaman berubah"
[ -z "$(ls -A "$DATA/update-backup.json")" ] \
  || die "tmp metadata masuk ke direktori tujuan"
new_case metadatasymlink
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
printf 'korban' > "$CASE/victim"
ln -s "$CASE/victim" "$DATA/update-backup.json"
run_install
assert_eq "$RC" "0" "metadata symlink tujuan install sukses"
assert_eq "$(cat "$CASE/victim")" "korban" "target symlink metadata tidak ditimpa"
assert_metadata "$DATA" "0.8.0" "$(bin_path)" "$(bin_path).bak"
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak metadata symlink"
ok "metadata gagal peringatan saja; symlink tujuan diganti atomik aman"

# ---------- 41. path HOME ber-backslash: hash + JSON metadata tetap benar ----------
new_case 'back\slash'
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
run_install
assert_eq "$RC" "0" "install HOME ber-backslash sukses"
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak HOME ber-backslash"
assert_metadata "$DATA" "0.8.0" "$(bin_path)" "$(bin_path).bak"
ok "hash disk dan escape JSON metadata aman untuk path ber-backslash"

# ---------- 42. reinstall identik tidak merusak backup rollback ----------
new_case reinstall-identik
printf 'binary-lama' > "$(bin_path)"
printf '0.8.0\n' > "$(ver_path)"
run_install
assert_eq "$RC" "0" "install pertama sukses"
assert_bin_is_target "binary target terpasang"
assert_eq "$(cat "$(bin_path).bak")" "binary-lama" ".bak versi lama"
_meta_before="$(cat "$DATA/update-backup.json")"
run_install
assert_eq "$RC" "0" "reinstall identik sukses"
assert_contains "$OUT" "sudah versi terbaru" "reinstall identik dilaporkan jujur"
assert_contains "$OUT" "backup rollback lama tidak disentuh" "backup disebut tidak disentuh"
assert_bin_is_target "binary tetap target"
assert_eq "$(cat "$(bin_path).bak")" "binary-lama" \
  ".bak lama TIDAK tertimpa salinan versi sama"
assert_eq "$(cat "$(ver_path).bak")" "0.8.0" "VERSION.bak lama utuh"
assert_eq "$(cat "$DATA/update-backup.json")" "$_meta_before" \
  "metadata rollback tidak ditulis ulang"
ok "reinstall identik tidak merusak backup rollback"


# ---------- migrasi nama lama 9router-termux -> nekorouter ----------
new_case migrasi
rm -rf "$HOME_DIR/nekorouter"
mkdir -p "$HOME_DIR/9router-termux" "$HOME_DIR/.9router-termux"
# shellcheck disable=SC2016
printf '#!/bin/sh\n[ "$1" = stop ] && exit 0\nexit 1\n' > "$HOME_DIR/9router-termux/9router-termux"
chmod +x "$HOME_DIR/9router-termux/9router-termux"
printf '0.8.0\n' > "$HOME_DIR/9router-termux/VERSION"
printf 'data-lama' > "$HOME_DIR/.9router-termux/data.sqlite"
run_install_no_data
assert_eq "$RC" "0" "install migrasi sukses"
assert_contains "$OUT" "Data lama dimigrasi" "migrasi data dilaporkan"
assert_eq "$(cat "$HOME_DIR/.nekorouter/data.sqlite")" "data-lama" "data lama pindah utuh"
[ ! -e "$HOME_DIR/.9router-termux" ] || die "data lama masih ada sesudah migrasi"
[ ! -e "$HOME_DIR/9router-termux" ] || die "folder lama masih ada sesudah migrasi"
ls -d "$HOME_DIR"/.nekorouter-migration-backup-* >/dev/null 2>&1 \
  || die "backup pengaman migrasi tidak ada"
assert_bin_is_target "binary baru terpasang sesudah migrasi"
ok "migrasi nama lama data dan folder"

new_case migrasi-dua-data
mkdir -p "$HOME_DIR/.9router-termux" "$HOME_DIR/.nekorouter"
printf 'lama' > "$HOME_DIR/.9router-termux/data.sqlite"
printf 'baru' > "$HOME_DIR/.nekorouter/data.sqlite"
run_install_no_data
[ "$RC" -ne 0 ] || die "dua data sama-sama ada harus ditolak"
assert_eq "$(cat "$HOME_DIR/.9router-termux/data.sqlite")" "lama" "data lama tidak disentuh"
assert_eq "$(cat "$HOME_DIR/.nekorouter/data.sqlite")" "baru" "data baru tidak disentuh"
ok "migrasi menolak dua data sama-sama ada"

# install.sh tidak boleh menyimpan hash mati.
if grep -Eq 'SHA="[0-9a-f]{64}"' "$ROOT/install.sh"; then
  die "install.sh masih hash mati"
fi
# Kontrak format shell<->Rust dan workflow tidak boleh drift diam-diam.
grep -Fq '"start_time":"%s"' "$ROOT/install.sh" \
  || die "install.sh tidak menulis start_time string"
grep -Fq 'v["start_time"].as_str()' "$ROOT/src/cli.rs" \
  || die "kontrak Rust start_time string berubah; sesuaikan install.sh"
grep -Fq '"start_time": st.start_time.to_string()' "$ROOT/src/main.rs" \
  || die "kontrak health main.rs start_time string berubah"
grep -Fq 'parse_semver_exact' "$ROOT/src/cli.rs" \
  || die "kontrak semver exact Rust berubah"
if grep -Fq '(-[0-9A-Za-z-]' "$ROOT/install.sh" \
   || grep -Fq '(-[0-9A-Za-z-]' "$ROOT/.github/workflows/build.yml"; then
  die "semver prerelease/build masih diterima install/workflow"
fi
grep -Fq 'src/cli.rs' "$ROOT/.github/workflows/install.yml" \
  || die "install workflow tidak trigger src/cli.rs"
grep -Fq 'src/main.rs' "$ROOT/.github/workflows/install.yml" \
  || die "install workflow tidak trigger src/main.rs (health contract)"
grep -Fq 'cancel-in-progress: false' "$ROOT/.github/workflows/build.yml" \
  || die "build workflow tidak antre (cancel-in-progress false)"
python3 - "$ROOT/.github/workflows/build.yml" <<'PYEOF' || die "permissions build workflow salah"
import re, sys
text = open(sys.argv[1]).read()
# Top-level dan job test read; hanya build-termux write.
assert text.count("contents: write") == 1, text
assert text.count("contents: read") >= 2, text
build = text.split("build-termux:", 1)[1]
assert "contents: write" in build.split("steps:", 1)[0], build
PYEOF
grep -Fq 'main maju dengan perubahan source/build' \
  "$ROOT/.github/workflows/build.yml" \
  || die "build workflow tidak gagal jelas saat main maju source berubah"
grep -Fq 'verify_trio origin/main' "$ROOT/.github/workflows/build.yml" \
  || die "build workflow tidak verifikasi VERSION vs Cargo sesudah rebase"
echo "test_install OK ($PASS skenario)"
